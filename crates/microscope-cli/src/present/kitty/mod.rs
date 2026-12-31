//! Sans-I/O Kitty graphics protocol engine, streaming escape parser, and
//! inline scrollback renderer.

pub mod encode;
pub mod engine;
pub mod inline;
pub mod parser;

#[cfg(test)]
mod tests;

pub use encode::{
    APC_CHUNK_RAW_BYTES, HIGH_BYTE_ID_MAX, HIGH_BYTE_ID_MIN, INLINE_MAX_LEVELS, KittyFormat,
    PROBE_PNG_1X1, build_probe_sequence, clamp_inline_rows, encode_delete_id, encode_inline_frame,
    encode_inline_park_below, encode_transmit_apc, high_byte_id_from_raw, random_image_id,
    sanitize_terminal_text,
};
pub use engine::{EngineEvent, PROBE_TIMEOUT_MS, ProbeOutcome, ProtocolEngine, TerminalCaps};
pub use inline::{
    InlineGeometry, InlineOutcome, compute_inline_geometry, inline_tty_preflight,
    render_inline_to_terminal,
};
pub use parser::{KeyEvent, MAX_SEQ_BYTES, MouseEvent, MouseKind, TermEvent, TerminalParser};
