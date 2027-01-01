//! Streaming byte-by-byte terminal reply and input parser for `APC`, `CSI`,
//! `DCS`, `OSC`, and UTF-8 across arbitrary `read()` chunk splits.

/// Hard cap on buffered bytes inside a single in-flight escape sequence so
/// hostile or malformed terminal streams cannot exhaust memory.
pub const MAX_SEQ_BYTES: usize = 4_096;

/// Mouse button / wheel action decoded from SGR (`CSI < btn ; x ; y M|m`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Press(u8),
    Release(u8),
    Move(u8),
    WheelUp,
    WheelDown,
}

/// Decoded mouse pointer event (1-based cells or pixels depending on `?1016`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub x: u32,
    pub y: u32,
    pub modifiers: u8,
}

/// Decoded keyboard event (legacy CSI + Kitty keyboard `CSI ... u` + UTF-8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    Ctrl(char),
    Enter,
    Esc,
    Backspace,
    Tab,
    BackTab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}

/// Parsed terminal response or interactive user input event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermEvent {
    /// Kitty graphics APC reply (`ESC _ G ... ; OK|ERR ESC \`).
    KittyReply {
        id: Option<u32>,
        ok: bool,
        message: String,
    },
    /// Primary Device Attributes (`CSI ? ... c`).
    Da1,
    /// `DECRPM` reply to `DECRQM` (`CSI ? <mode> ; <value> $ y`).
    Decrqm { mode: u16, value: u8 },
    /// Cell pixel size (`CSI 6 ; <height> ; <width> t`).
    CellPixelSize { height_px: u16, width_px: u16 },
    /// Text-area pixel size (`CSI 4 ; <height> ; <width> t`).
    AreaPixelSize { height_px: u16, width_px: u16 },
    /// Color scheme DSR (`CSI ? 997 ; 1|2 n`): `1` = dark, `2` = light.
    ColorScheme { dark: bool },
    /// Kitty keyboard flags query reply (`CSI ? <flags> u`).
    KittyKeyboardFlags(u8),
    /// Focus in/out (`CSI I` / `CSI O`).
    Focus(bool),
    /// SGR mouse event (`CSI < btn ; x ; y M|m`).
    Mouse(MouseEvent),
    /// Keyboard event.
    Key(KeyEvent),
    /// Bracketed paste payload (`CSI 200 ~ ... CSI 201 ~`).
    Paste(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Ss3,
    Csi,
    Apc,
    ApcEsc,
    Dcs,
    DcsEsc,
    Osc,
    OscEsc,
}

/// Streaming, allocation-bounded parser for PTY reply and input byte streams.
pub struct TerminalParser {
    state: State,
    buf: Vec<u8>,
    seq_overflowed: bool,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_expected: usize,
    in_paste: bool,
    paste_buf: Vec<u8>,
}

impl Default for TerminalParser {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalParser {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: State::Ground,
            buf: Vec::new(),
            seq_overflowed: false,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            in_paste: false,
            paste_buf: Vec::new(),
        }
    }

    /// Feeds an arbitrary slice of bytes (even 1 byte at a time) and appends
    /// any completed [`TermEvent`]s to `out`.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<TermEvent>) {
        for &b in bytes {
            self.step(b, out);
        }
    }

    /// Flushes a solitary pending `ESC` key (e.g. when the user pressed `Esc` and
    /// no follow-up sequence bytes arrived before the escape timeout).
    pub fn flush_pending_esc(&mut self, out: &mut Vec<TermEvent>) {
        if self.state == State::Esc {
            self.state = State::Ground;
            if !self.in_paste {
                out.push(TermEvent::Key(KeyEvent::Esc));
            }
        }
    }

    /// Returns `true` iff the parser is currently buffering a solitary `ESC` byte.
    #[must_use]
    pub const fn has_pending_esc(&self) -> bool {
        matches!(self.state, State::Esc)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "byte-level VT state machine handles Ground/Esc/Csi/Apc/Dcs/Osc cleanly"
    )]
    fn step(&mut self, b: u8, out: &mut Vec<TermEvent>) {
        match self.state {
            State::Ground => self.step_ground(b, out),
            State::Esc => match b {
                b'O' => {
                    self.state = State::Ss3;
                }
                b'[' => {
                    self.buf.clear();
                    self.seq_overflowed = false;
                    self.state = State::Csi;
                }
                b'_' => {
                    self.buf.clear();
                    self.seq_overflowed = false;
                    self.state = State::Apc;
                }
                b'P' => {
                    self.buf.clear();
                    self.seq_overflowed = false;
                    self.state = State::Dcs;
                }
                b']' => {
                    self.buf.clear();
                    self.seq_overflowed = false;
                    self.state = State::Osc;
                }
                0x1B => {
                    if !self.in_paste {
                        out.push(TermEvent::Key(KeyEvent::Esc));
                    }
                    self.state = State::Esc;
                }
                _ => {
                    // Alt+<key> or unknown 2-byte ESC sequence: drop cleanly.
                    self.state = State::Ground;
                }
            },
            State::Ss3 => {
                self.state = State::Ground;
                if !self.in_paste {
                    let key = match b {
                        b'A' => Some(KeyEvent::Up),
                        b'B' => Some(KeyEvent::Down),
                        b'C' => Some(KeyEvent::Right),
                        b'D' => Some(KeyEvent::Left),
                        b'H' => Some(KeyEvent::Home),
                        b'F' => Some(KeyEvent::End),
                        _ => None,
                    };
                    if let Some(k) = key {
                        out.push(TermEvent::Key(k));
                    }
                }
            }
            State::Csi => {
                if b == 0x1B {
                    // Aborted CSI followed by new ESC.
                    self.buf.clear();
                    self.seq_overflowed = false;
                    self.state = State::Esc;
                    return;
                }
                if self.buf.len() < MAX_SEQ_BYTES {
                    self.buf.push(b);
                } else {
                    self.seq_overflowed = true;
                }
                // CSI final byte is in 0x40..=0x7E.
                if (0x40..=0x7E).contains(&b) {
                    let seq = std::mem::take(&mut self.buf);
                    let overflowed = self.seq_overflowed;
                    self.seq_overflowed = false;
                    self.state = State::Ground;
                    if !overflowed {
                        self.dispatch_csi(&seq, out);
                    }
                }
            }
            State::Apc => {
                if b == 0x1B {
                    self.state = State::ApcEsc;
                } else if self.buf.len() < MAX_SEQ_BYTES {
                    self.buf.push(b);
                } else {
                    self.seq_overflowed = true;
                }
            }
            State::ApcEsc => {
                if b == b'\\' {
                    let payload = std::mem::take(&mut self.buf);
                    let overflowed = self.seq_overflowed;
                    self.seq_overflowed = false;
                    self.state = State::Ground;
                    if !overflowed && let Some(ev) = parse_apc(&payload) {
                        out.push(ev);
                    }
                } else {
                    // Per ECMA-48, ESC + non-`\` aborts the string and starts a new ESC sequence.
                    self.buf.clear();
                    self.seq_overflowed = false;
                    self.state = State::Esc;
                    self.step(b, out);
                }
            }
            State::Dcs => {
                if b == 0x1B {
                    self.state = State::DcsEsc;
                } else if self.buf.len() < MAX_SEQ_BYTES {
                    self.buf.push(b);
                } else {
                    self.seq_overflowed = true;
                }
            }
            State::Osc => {
                if b == 0x07 {
                    self.buf.clear();
                    self.seq_overflowed = false;
                    self.state = State::Ground;
                } else if b == 0x1B {
                    self.state = State::OscEsc;
                } else if self.buf.len() < MAX_SEQ_BYTES {
                    self.buf.push(b);
                } else {
                    self.seq_overflowed = true;
                }
            }
            State::DcsEsc | State::OscEsc => {
                self.buf.clear();
                self.seq_overflowed = false;
                if b == b'\\' {
                    self.state = State::Ground;
                } else {
                    self.state = State::Esc;
                    self.step(b, out);
                }
            }
        }
    }

    fn step_ground(&mut self, b: u8, out: &mut Vec<TermEvent>) {
        if b == 0x1B {
            self.utf8_len = 0;
            self.utf8_expected = 0;
            self.state = State::Esc;
            return;
        }
        if self.in_paste {
            if self.paste_buf.len() < MAX_SEQ_BYTES {
                self.paste_buf.push(b);
            }
            return;
        }

        // Handle in-flight multi-byte UTF-8 continuation bytes.
        if self.utf8_expected > 0 {
            if (b & 0xC0) == 0x80
                && let Some(slot) = self.utf8_buf.get_mut(self.utf8_len)
            {
                *slot = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_expected {
                    if let Some(slice) = self.utf8_buf.get(..self.utf8_len)
                        && let Ok(s) = std::str::from_utf8(slice)
                        && let Some(ch) = s.chars().next()
                        && !ch.is_control()
                    {
                        out.push(TermEvent::Key(KeyEvent::Char(ch)));
                    }
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                }
                return;
            }
            // Invalid continuation: reset and re-process `b`.
            self.utf8_len = 0;
            self.utf8_expected = 0;
        }

        match b {
            b'\r' | b'\n' => out.push(TermEvent::Key(KeyEvent::Enter)),
            b'\t' => out.push(TermEvent::Key(KeyEvent::Tab)),
            0x7F | 0x08 => out.push(TermEvent::Key(KeyEvent::Backspace)),
            0x01..=0x1A => {
                let letter = (b - 1 + b'a') as char;
                out.push(TermEvent::Key(KeyEvent::Ctrl(letter)));
            }
            0x20..=0x7E => out.push(TermEvent::Key(KeyEvent::Char(b as char))),
            0xC2..=0xDF => {
                self.utf8_buf[0] = b;
                self.utf8_len = 1;
                self.utf8_expected = 2;
            }
            0xE0..=0xEF => {
                self.utf8_buf[0] = b;
                self.utf8_len = 1;
                self.utf8_expected = 3;
            }
            0xF0..=0xF4 => {
                self.utf8_buf[0] = b;
                self.utf8_len = 1;
                self.utf8_expected = 4;
            }
            _ => {}
        }
    }

    fn dispatch_csi(&mut self, seq: &[u8], out: &mut Vec<TermEvent>) {
        let Some((&final_byte, params_bytes)) = seq.split_last() else {
            return;
        };
        let Ok(params) = std::str::from_utf8(params_bytes) else {
            return;
        };

        // Bracketed paste start/end (`CSI 200 ~` / `CSI 201 ~`).
        if final_byte == b'~' {
            if params == "200" {
                self.in_paste = true;
                self.paste_buf.clear();
                return;
            }
            if params == "201" {
                self.in_paste = false;
                let raw = std::mem::take(&mut self.paste_buf);
                let text = String::from_utf8_lossy(&raw).into_owned();
                out.push(TermEvent::Paste(text));
                return;
            }
        }
        if self.in_paste {
            return;
        }

        if let Some(ev) = parse_csi_event(final_byte, params) {
            out.push(ev);
        }
    }
}

fn parse_csi_event(final_byte: u8, params: &str) -> Option<TermEvent> {
    if final_byte == b'c' && params.starts_with('?') {
        return Some(TermEvent::Da1);
    }

    if final_byte == b'y'
        && let Some(inner) = params.strip_prefix('?').and_then(|s| s.strip_suffix('$'))
        && let Some((m, v)) = inner.split_once(';')
        && let (Ok(mode), Ok(value)) = (m.parse::<u16>(), v.parse::<u8>())
    {
        return Some(TermEvent::Decrqm { mode, value });
    }

    if final_byte == b't' {
        let mut parts = params.split(';');
        if let (Some(kind), Some(h_s), Some(w_s)) = (parts.next(), parts.next(), parts.next())
            && let (Ok(height_px), Ok(width_px)) = (h_s.parse::<u16>(), w_s.parse::<u16>())
        {
            return match kind {
                "6" => Some(TermEvent::CellPixelSize {
                    height_px,
                    width_px,
                }),
                "4" => Some(TermEvent::AreaPixelSize {
                    height_px,
                    width_px,
                }),
                _ => None,
            };
        }
    }

    if final_byte == b'n'
        && let Some(rest) = params.strip_prefix("?997;")
    {
        return match rest {
            "1" => Some(TermEvent::ColorScheme { dark: true }),
            "2" => Some(TermEvent::ColorScheme { dark: false }),
            _ => None,
        };
    }

    if final_byte == b'u' {
        if let Some(rest) = params.strip_prefix('?') {
            return rest.parse::<u8>().ok().map(TermEvent::KittyKeyboardFlags);
        }
        return parse_kitty_key_u(params).map(TermEvent::Key);
    }

    if (final_byte == b'M' || final_byte == b'm')
        && let Some(rest) = params.strip_prefix('<')
    {
        return parse_sgr_mouse(rest, final_byte == b'M').map(TermEvent::Mouse);
    }

    parse_csi_nav_or_focus(final_byte, params)
}

fn is_kitty_release_event(params: &str) -> bool {
    params.split(';').nth(1).and_then(|m| m.split(':').nth(1)) == Some("3")
}

fn parse_csi_nav_or_focus(final_byte: u8, params: &str) -> Option<TermEvent> {
    if params.is_empty() && final_byte == b'I' {
        return Some(TermEvent::Focus(true));
    }
    if params.is_empty() && final_byte == b'O' {
        return Some(TermEvent::Focus(false));
    }
    // Filter key-release events under Kitty keyboard protocol (`CSI 1;1:3A`, `CSI 5;1:3~`, etc.).
    if is_kitty_release_event(params) {
        return None;
    }
    let key = match final_byte {
        b'A' => KeyEvent::Up,
        b'B' => KeyEvent::Down,
        b'C' => KeyEvent::Right,
        b'D' => KeyEvent::Left,
        b'H' => KeyEvent::Home,
        b'F' => KeyEvent::End,
        b'Z' => KeyEvent::BackTab,
        b'~' => match params.split(';').next().unwrap_or("") {
            "1" | "7" => KeyEvent::Home,
            "4" | "8" => KeyEvent::End,
            "5" => KeyEvent::PageUp,
            "6" => KeyEvent::PageDown,
            _ => return None,
        },
        _ => return None,
    };
    Some(TermEvent::Key(key))
}

fn parse_apc(payload: &[u8]) -> Option<TermEvent> {
    let rest = payload.strip_prefix(b"G")?;
    let text = std::str::from_utf8(rest).ok()?;
    let (meta, msg) = text.split_once(';')?;
    let mut id = None;
    for kv in meta.split(',') {
        if let Some(v) = kv.strip_prefix("i=") {
            id = v.parse::<u32>().ok();
        }
    }
    Some(TermEvent::KittyReply {
        id,
        ok: msg == "OK",
        message: msg.to_owned(),
    })
}

fn parse_sgr_mouse(rest: &str, pressed: bool) -> Option<MouseEvent> {
    let mut parts = rest.split(';');
    let btn: u32 = parts.next()?.parse().ok()?;
    let x: u32 = parts.next()?.parse().ok()?;
    let y: u32 = parts.next()?.parse().ok()?;
    let modifiers = u8::try_from((btn >> 2) & 0x7).unwrap_or(0);
    let button = u8::try_from(btn & 0x3).unwrap_or(0);
    let is_wheel = (btn & 64) != 0;
    let is_motion = (btn & 32) != 0;
    let kind = if is_wheel {
        match button {
            0 => MouseKind::WheelUp,
            1 => MouseKind::WheelDown,
            _ => return None,
        }
    } else if is_motion {
        MouseKind::Move(button)
    } else if pressed {
        MouseKind::Press(button)
    } else {
        MouseKind::Release(button)
    };
    Some(MouseEvent {
        kind,
        x,
        y,
        modifiers,
    })
}

fn parse_kitty_key_u(params: &str) -> Option<KeyEvent> {
    // Ignore key-release events (`:3` event type in Kitty keyboard protocol);
    // allow press (`:1` or omitted) and repeat (`:2`).
    if is_kitty_release_event(params) {
        return None;
    }
    let mut parts = params.split(';');
    let key_part = parts.next()?;
    let mut key_sub = key_part.split(':');
    let base_cp: u32 = key_sub.next()?.parse().ok()?;
    let shifted_cp: Option<u32> = key_sub.next().and_then(|s| s.parse().ok());

    let mod_part = parts.next().and_then(|m| m.split(':').next());
    let mods: u32 = mod_part
        .and_then(|m| m.parse::<u32>().ok())
        .map_or(0, |m| m.saturating_sub(1));

    let shift = (mods & 1) != 0;
    let alt = (mods & 2) != 0;
    let ctrl = (mods & 4) != 0;
    let super_key = (mods & 8) != 0;
    if alt || super_key {
        return None;
    }
    let cp = if shift && !ctrl {
        shifted_cp.unwrap_or(base_cp)
    } else {
        base_cp
    };

    match cp {
        13 | 57_414 => Some(KeyEvent::Enter),
        27 => Some(KeyEvent::Esc),
        127 | 8 => Some(KeyEvent::Backspace),
        9 => Some(if shift {
            KeyEvent::BackTab
        } else {
            KeyEvent::Tab
        }),
        // Filter Kitty Private Use Area functional/modifier codepoints (U+E000..=U+F8FF).
        0xE000..=0xF8FF => None,
        _ => {
            let ch = char::from_u32(cp)?;
            if ch.is_control() {
                return None;
            }
            if ctrl && ch.is_ascii_alphabetic() {
                Some(KeyEvent::Ctrl(ch.to_ascii_lowercase()))
            } else if shift && !ctrl && shifted_cp.is_none() && ch.is_ascii_lowercase() {
                Some(KeyEvent::Char(ch.to_ascii_uppercase()))
            } else {
                Some(KeyEvent::Char(ch))
            }
        }
    }
}
