//! Pure Kitty graphics protocol APC encoding, `3,072`-byte chunking,
//! randomized high-byte image IDs, inline placement framing, and control-byte
//! sanitization.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

/// Maximum raw payload bytes per APC chunk (`3,072` bytes = `4,096` base64 chars).
pub const APC_CHUNK_RAW_BYTES: usize = 3_072;

/// Inclusive lower bound for randomized high-byte image IDs (`0x0100_0000`).
pub const HIGH_BYTE_ID_MIN: u32 = 0x0100_0000;
/// Inclusive upper bound for randomized high-byte image IDs (`0x7FFF_FFFF`).
pub const HIGH_BYTE_ID_MAX: u32 = 0x7FFF_FFFF;

/// Maximum inline stack levels before capping vertical height (`22 * 22 = 484` logical px).
pub const INLINE_MAX_LEVELS: usize = 22;

/// Valid 70-byte 1x1 RGBA8 PNG used as a fallback constant for the `f=100` probe.
///
/// Matches `microscope_visual::encode_rgba_png(1, 1, &[0, 0, 0, 255])`.
pub const PROBE_PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
    0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, // IHDR len + type
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
    0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, // 8-bit RGBA + CRC
    0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, // IDAT len + type
    0x78, 0x01, 0x63, 0x62, 0x60, 0x60, 0xF8, 0x0F, 0x00, 0x01, 0x0E, 0x01, 0x02, 0x4A, 0xF9, 0x74,
    0x7E, // IDAT CRC
    0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82, // IEND
];

/// Wire pixel encoding negotiated during the capability probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyFormat {
    /// `f=100`: Up-filtered RGBA8 PNG (preferred when probe `<id1>` succeeds).
    Png,
    /// `f=32,o=z`: raw zlib-compressed RGBA8 (fallback when PNG probe is rejected).
    ZlibRgba,
}

/// Generates a randomized nonzero high-byte image ID in `0x0100_0000..=0x7FFF_FFFF`
/// so cleanup deletes only images owned by this session.
#[must_use]
pub fn random_image_id() -> u32 {
    let mut bytes = [0u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        // Fallback entropy from process id + monotonic address if OS CSPRNG fails.
        let pid = std::process::id();
        bytes = pid.wrapping_mul(0x9E37_79B9).to_ne_bytes();
    }
    high_byte_id_from_raw(u32::from_ne_bytes(bytes))
}

/// Maps any raw `u32` into the reserved high-byte ID range `0x0100_0000..=0x7FFF_FFFF`.
#[must_use]
pub const fn high_byte_id_from_raw(raw: u32) -> u32 {
    let span = HIGH_BYTE_ID_MAX - HIGH_BYTE_ID_MIN + 1;
    HIGH_BYTE_ID_MIN + (raw % span)
}

/// Builds the single batched capability probe fenced by `DA1` (`CSI c`).
///
/// Queries:
/// 1. 1x1 RGB direct graphics query (`a=q,i=<rgb_id>,f=24,s=1,v=1,t=d;AAAA`)
/// 2. 1x1 PNG direct graphics query (`a=q,i=<png_id>,f=100,t=d;<base64>`)
/// 3. `DECRQM` for SGR-Pixel mouse (`CSI ? 1016 $ p`)
/// 4. Cell pixel dimensions (`CSI 16 t`)
/// 5. Text-area pixel dimensions (`CSI 14 t`)
/// 6. Dark/light color scheme DSR (`CSI ? 996 n`)
/// 7. Kitty keyboard flags (`CSI ? u`)
/// 8. `DA1` end-of-batch fence (`CSI c`)
#[must_use]
pub fn build_probe_sequence(rgb_id: u32, png_id: u32) -> Vec<u8> {
    let png_bytes = microscope_visual::encode_rgba_png(1, 1, &[0, 0, 0, 255])
        .unwrap_or_else(|_| PROBE_PNG_1X1.to_vec());
    let png_b64 = BASE64.encode(&png_bytes);
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(format!("\x1b_Ga=q,i={rgb_id},f=24,s=1,v=1,t=d;AAAA\x1b\\").as_bytes());
    out.extend_from_slice(format!("\x1b_Ga=q,i={png_id},f=100,t=d;{png_b64}\x1b\\").as_bytes());
    out.extend_from_slice(b"\x1b[?1016$p\x1b[16t\x1b[14t\x1b[?996n\x1b[?u\x1b[c");
    out
}

/// Encodes a Kitty graphics transmit-and-display (`a=T,t=d,C=1`) APC sequence,
/// chunked at `3,072` raw bytes (`4,096` base64 chars).
///
/// Chunk 0 carries all command keys plus `c=<cols>,r=<rows>,C=1,m=<0|1>`.
/// Middle chunks carry *only* `m=1`, and the final chunk carries *only* `m=0`.
#[must_use]
pub fn encode_transmit_apc(
    id: u32,
    format: KittyFormat,
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
    payload: &[u8],
) -> Vec<u8> {
    let header_keys = match format {
        KittyFormat::Png => {
            format!("a=T,t=d,C=1,i={id},f=100,c={cols},r={rows}")
        }
        KittyFormat::ZlibRgba => {
            format!("a=T,t=d,C=1,i={id},f=32,o=z,s={width},v={height},c={cols},r={rows}")
        }
    };

    let estimated_b64 = payload.len().div_ceil(3) * 4;
    let estimated_chunks = payload.len().div_ceil(APC_CHUNK_RAW_BYTES).max(1);
    let mut out =
        Vec::with_capacity(estimated_b64 + estimated_chunks * 16 + header_keys.len() + 16);

    if payload.len() <= APC_CHUNK_RAW_BYTES {
        out.extend_from_slice(b"\x1b_G");
        out.extend_from_slice(header_keys.as_bytes());
        out.extend_from_slice(b",m=0;");
        let b64 = BASE64.encode(payload);
        out.extend_from_slice(b64.as_bytes());
        out.extend_from_slice(b"\x1b\\");
        return out;
    }

    let mut chunks = payload.chunks(APC_CHUNK_RAW_BYTES).peekable();
    let mut chunk_idx = 0usize;
    let mut b64_buf = String::with_capacity(4_096);
    while let Some(chunk) = chunks.next() {
        let more = chunks.peek().is_some();
        b64_buf.clear();
        BASE64.encode_string(chunk, &mut b64_buf);
        out.extend_from_slice(b"\x1b_G");
        if chunk_idx == 0 {
            out.extend_from_slice(header_keys.as_bytes());
            out.extend_from_slice(if more { b",m=1;" } else { b",m=0;" });
        } else {
            out.extend_from_slice(if more { b"m=1;" } else { b"m=0;" });
        }
        out.extend_from_slice(b64_buf.as_bytes());
        out.extend_from_slice(b"\x1b\\");
        chunk_idx += 1;
    }
    out
}

/// Encodes a quiet deletion of a single owned image ID (`a=d,d=I,i=<id>`).
///
/// Uses uppercase `I` so the image data and all its placements are freed without
/// touching any foreign IDs; note that `a=d` emits no reply.
#[must_use]
pub fn encode_delete_id(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={id}\x1b\\").into_bytes()
}

/// Clamps inline image height in terminal cell rows to `ws_row.saturating_sub(1)`.
///
/// Returns `None` when the terminal pane has fewer than 2 rows or `desired_rows == 0`,
/// because `CSI <N> A` clamps at screen row 1 and cannot reverse-scroll above the viewport.
#[must_use]
pub const fn clamp_inline_rows(desired_rows: u16, ws_row: u16) -> Option<u16> {
    if ws_row < 2 || desired_rows == 0 {
        return None;
    }
    let max_rows = ws_row.saturating_sub(1);
    let clamped = if desired_rows < max_rows {
        desired_rows
    } else {
        max_rows
    };
    Some(clamped)
}

/// Builds the full inline scrollback placement frame:
/// 1. Reserves `rows` vertical lines via `\n` × `rows` (scrolling scrollback cleanly).
/// 2. Moves cursor back up `CSI <rows> A\r` to column 1 of the reserved top row.
/// 3. Emits chunked `a=T,t=d,C=1,c=<cols>,r=<rows>` APC payload.
#[must_use]
pub fn encode_inline_frame(
    id: u32,
    format: KittyFormat,
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
    payload: &[u8],
) -> Vec<u8> {
    let apc = encode_transmit_apc(id, format, width, height, cols, rows, payload);
    let mut out = Vec::with_capacity(usize::from(rows) + 16 + apc.len());
    out.resize(usize::from(rows), b'\n');
    out.extend_from_slice(format!("\x1b[{rows}A\r").as_bytes());
    out.extend_from_slice(&apc);
    out
}

/// Moves the cursor to column 1 of the row immediately below an inline image.
///
/// Omits a trailing newline so full-height `ws_row - 1` placements starting at the
/// bottom terminal row never scroll row 0 off-screen.
#[must_use]
pub fn encode_inline_park_below(rows: u16) -> Vec<u8> {
    format!("\x1b[{rows}B\r").into_bytes()
}

/// Anchors an alt-screen full-frame Kitty graphics placement at row 1, col 1 (`CSI 1;1H`).
#[must_use]
pub fn encode_alt_frame(
    id: u32,
    format: KittyFormat,
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
    payload: &[u8],
) -> Vec<u8> {
    let apc = encode_transmit_apc(id, format, width, height, cols, rows, payload);
    let mut out = Vec::with_capacity(8 + apc.len());
    out.extend_from_slice(b"\x1b[1;1H");
    out.extend_from_slice(&apc);
    out
}

/// Encodes the interactive alt-screen entry sequence.
///
/// Enables `?1049h` (alt-screen), `?25l` (hide cursor), `?2004h` (bracketed paste),
/// `?1004h` (focus), `?2031h` (theme notifications), `?1003h` + `?1006h`
/// (+ `?1016h` when pixel mouse was probed), and `CSI > 1 u` (Kitty keyboard).
#[must_use]
pub fn encode_enter_alt_modes(pixel_mouse: bool, kitty_keyboard: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(
        b"\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[?1004h\x1b[?2031h\x1b[?1003h\x1b[?1006h",
    );
    if pixel_mouse {
        out.extend_from_slice(b"\x1b[?1016h");
    }
    if kitty_keyboard {
        out.extend_from_slice(b"\x1b[>1u");
    }
    out.extend_from_slice(b"\x1b[2J\x1b[1;1H");
    out
}

/// Encodes the strict reverse-order teardown sequence:
/// deletes owned Kitty placements, pops Kitty keyboard, disables mouse/theme/focus/paste,
/// restores cursor visibility, and leaves alt-screen.
#[must_use]
pub fn encode_leave_alt_modes(
    pixel_mouse: bool,
    kitty_keyboard: bool,
    owned_ids: &[u32],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(owned_ids.len() * 24 + 112);
    // Close any in-progress synchronized update, re-enable DECAWM auto-wrap, and reset SGR.
    out.extend_from_slice(b"\x1b[?2026l\x1b[?7h\x1b[0m");
    for &id in owned_ids {
        out.extend_from_slice(&encode_delete_id(id));
    }
    if kitty_keyboard {
        out.extend_from_slice(b"\x1b[<u");
    }
    if pixel_mouse {
        out.extend_from_slice(b"\x1b[?1016l");
    }
    out.extend_from_slice(
        b"\x1b[?1006l\x1b[?1003l\x1b[?2031l\x1b[?1004l\x1b[?2004l\x1b[?25h\x1b[?1049l",
    );
    out
}

/// Conservative display-cell width estimate for terminal status strip clamping
/// (counts wide CJK / Emoji blocks as 2 cells; combined with `DECAWM` off).
const fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if cp < 0x1100 {
        return 1;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        2
    } else {
        1
    }
}

/// Truncates `text` safely to at most `max_cols` terminal display cells.
fn truncate_cols(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean = sanitize_terminal_text(text);
    let mut out = String::with_capacity(clean.len().min(max_cols * 4));
    let mut used = 0usize;
    for ch in clean.chars() {
        let w = char_display_width(ch);
        if used + w > max_cols {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

/// Encodes 1–2 sanitized plain-text readout rows below the interactive chart.
///
/// Strips all C0/C1/ESC control bytes, disables `DECAWM` auto-wrap (`?7l`) while
/// writing the bottom rows, and clamps display width to `cols` so the readout can
/// never inject escape sequences or scroll the alt-screen viewport.
#[must_use]
pub fn encode_status_strip(
    chart_rows: u16,
    cols: u16,
    line1: &str,
    line2: Option<&str>,
) -> Vec<u8> {
    let max_cols = usize::from(cols);
    let row1 = chart_rows.saturating_add(1);
    let mut out = Vec::with_capacity(max_cols * 2 + 80);
    let clean1 = truncate_cols(line1, max_cols);
    out.extend_from_slice(b"\x1b[?7l");
    out.extend_from_slice(format!("\x1b[{row1};1H\x1b[2K\x1b[0m{clean1}").as_bytes());
    if let Some(l2) = line2 {
        let row2 = row1.saturating_add(1);
        let clean2 = truncate_cols(l2, max_cols);
        out.extend_from_slice(format!("\x1b[{row2};1H\x1b[2K\x1b[2m{clean2}\x1b[0m").as_bytes());
    }
    out.extend_from_slice(b"\x1b[?7h");
    out
}

/// Strips all C0 (`0x00..=0x1F`), DEL (`0x7F`), C1 (`U+0080..=U+009F`), and ESC (`0x1B`)
/// control characters from untrusted symbols, logs, and captions before writing to a TTY.
#[must_use]
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let code = u32::from(ch);
        if code <= 0x1F || code == 0x7F || (0x80..=0x9F).contains(&code) {
            continue;
        }
        out.push(ch);
    }
    out
}
