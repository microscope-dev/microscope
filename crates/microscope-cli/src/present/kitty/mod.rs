//! Sans-I/O Kitty graphics protocol engine, streaming escape parser,
//! inline scrollback renderer, and interactive alt-screen viewer.

pub mod encode;
pub mod engine;
pub mod inline;
pub mod parser;
pub mod presenter;
pub mod probe_tool;
pub mod viewer;

#[cfg(test)]
mod tests;

pub use encode::{
    APC_CHUNK_RAW_BYTES, HIGH_BYTE_ID_MAX, HIGH_BYTE_ID_MIN, INLINE_MAX_LEVELS, KittyFormat,
    PROBE_PNG_1X1, build_probe_sequence, clamp_inline_rows, encode_alt_frame, encode_delete_id,
    encode_enter_alt_modes, encode_inline_frame, encode_inline_park_below, encode_leave_alt_modes,
    encode_status_strip, encode_transmit_apc, high_byte_id_from_raw, random_image_id,
    sanitize_terminal_text,
};
pub use engine::{EngineEvent, PROBE_TIMEOUT_MS, ProbeOutcome, ProtocolEngine, TerminalCaps};
pub use inline::{
    EXIT_UNSUPPORTED_VISUAL, InlineGeometry, InlineOutcome, UnsupportedVisualError,
    VisualTerminalFailure, compute_inline_geometry, inline_tty_preflight,
    preflight_visual_terminal, probe_visual_terminal, render_inline_to_terminal,
    require_visual_terminal, visual_unsupported_message,
};
pub use parser::{KeyEvent, MAX_SEQ_BYTES, MouseEvent, MouseKind, TermEvent, TerminalParser};
pub use presenter::{
    InteractivePresenter, RTT_DOWNSCALE_THRESHOLD_MS, RenderKey, STATUS_ROWS, effective_scale_x10,
    map_mouse_to_logical, resolve_cell_metrics, resolve_cell_metrics_with_scale,
};
pub use probe_tool::{TermProbeOptions, TermProbeReport, run_term_probe};
pub use viewer::{
    ControllerAction, InteractiveController, InteractiveFrame, InteractiveOptions,
    InteractiveOutcome, TerminalGuard, run_interactive_viewer, run_interactive_viewer_with_options,
};

/// Kitty scales each axis to the requested cell count. Fit in device pixels
/// first, then extend the background to the next cell boundary. Keeping the
/// padded dimensions on the scene also keeps mouse coordinates in sync.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounded cell counts and raster scale"
)]
fn fit_scene(
    scene: &mut microscope_visual::ResolvedScene,
    cols: u16,
    rows: u16,
    (cw, ch): (f64, f64),
) -> (u16, u16, f32) {
    let scale = (f64::from(cols) * cw / scene.width).min(f64::from(rows) * ch / scene.height);
    let pad = |size: &mut f64, cell: f64, limit: u16| {
        let cells = (*size * scale / cell).ceil().clamp(1.0, f64::from(limit));
        *size = cells * cell / scale;
        cells as u16
    };
    (
        pad(&mut scene.width, cw, cols),
        pad(&mut scene.height, ch, rows),
        scale as f32,
    )
}
