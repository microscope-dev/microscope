//! Bounded LRU panel pixmap cache and card chrome builder for terminal dashboards.
//!
//! Keeps cached panel [`RasterImage`]s strictly within `48 MiB` (`BTreeMap`-backed
//! for deterministic eviction), and emits card frames, loading skeletons, stale
//! dimming, error badges, synchronized time hairlines, focus rings, and scrollbars.

use std::collections::BTreeMap;
use std::sync::Arc;

use microscope_visual::{
    Anchor, Color, CompositeFrame, CompositePanel, RasterImage, ResolvedBody, ResolvedScene,
    ResolvedShape, ThemeMode,
};

use crate::cli::profile::StacksArg;
use crate::present::kitty::{RenderKey, sanitize_terminal_text};

use super::board_layout::{BoardLayout, CARD_HEADER_H, CardRect, SCROLLBAR_GUTTER};
use super::board_query::{PanelData, QueryKey};
use super::dashboard::DashboardPanelSpec;
use super::run_watcher::RunLifecycle;

/// Strict upper bound (`48 MiB`) on cached panel RGBA8 pixmaps.
pub const MAX_PANEL_CACHE_BYTES: usize = 48 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PanelCacheKey {
    pub panel_idx: usize,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_x10: u16,
    pub dark_theme: bool,
    pub data_rev: u64,
    pub focus_rev: u64,
    pub compare_prev: bool,
    pub stacks: StacksArg,
}

pub(crate) struct CachedPanel {
    pub image: Arc<RasterImage>,
    pub scene: ResolvedScene,
    pub indices: Vec<usize>,
    pub bytes: usize,
    pub last_used: u64,
}

/// Deterministic byte-budgeted LRU cache of per-panel rasterized pixmaps.
pub(crate) struct PanelCache {
    entries: BTreeMap<PanelCacheKey, CachedPanel>,
    total_bytes: usize,
    max_bytes: usize,
    tick: u64,
}

impl PanelCache {
    pub(crate) const fn new(max_bytes: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            total_bytes: 0,
            max_bytes,
            tick: 0,
        }
    }

    pub(crate) fn contains(&self, key: &PanelCacheKey) -> bool {
        self.entries.contains_key(key)
    }

    pub(crate) fn get(&mut self, key: &PanelCacheKey) -> Option<&CachedPanel> {
        self.tick = self.tick.saturating_add(1);
        let entry = self.entries.get_mut(key)?;
        entry.last_used = self.tick;
        Some(entry)
    }

    pub(crate) fn latest_for_panel(&self, panel_idx: usize) -> Option<&CachedPanel> {
        self.entries
            .iter()
            .filter(|(k, _)| k.panel_idx == panel_idx)
            .max_by_key(|(_, v)| v.last_used)
            .map(|(_, v)| v)
    }

    /// Returns the most recently cached bitmap for `panel_idx` whose pixel
    /// dimensions, scale, and theme match the current card geometry so live
    /// refreshes can render stale-while-revalidate without blocking scroll.
    pub(crate) fn latest_for_panel_matching_size(
        &self,
        panel_idx: usize,
        width_px: u32,
        height_px: u32,
        scale_x10: u16,
        dark_theme: bool,
    ) -> Option<&CachedPanel> {
        self.entries
            .iter()
            .filter(|(k, _)| {
                k.panel_idx == panel_idx
                    && k.width_px == width_px
                    && k.height_px == height_px
                    && k.scale_x10 == scale_x10
                    && k.dark_theme == dark_theme
            })
            .max_by_key(|(_, v)| v.last_used)
            .map(|(_, v)| v)
    }

    pub(crate) fn insert(
        &mut self,
        key: PanelCacheKey,
        image: Arc<RasterImage>,
        scene: ResolvedScene,
        indices: Vec<usize>,
    ) {
        self.tick = self.tick.saturating_add(1);
        let bytes = image.rgba.len();
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.total_bytes.saturating_add(bytes) > self.max_bytes && !self.entries.is_empty() {
            let Some(victim_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(victim) = self.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(victim.bytes);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CachedPanel {
                image,
                scene,
                indices,
                bytes,
                last_used: self.tick,
            },
        );
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) const fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PanelLoadState {
    Loading,
    Ready {
        data: Box<PanelData>,
        stale: bool,
        rev: u64,
        fingerprint: u64,
    },
    Empty {
        stale: bool,
    },
    Error(String),
}

pub(crate) struct PanelSlot {
    pub spec: DashboardPanelSpec,
    pub query_key: Option<QueryKey>,
    pub state: PanelLoadState,
}

pub(crate) struct BoardPalette {
    pub bg: Color,
    pub card_bg: Color,
    pub header_bg: Color,
    pub border: Color,
    pub focus: Color,
    pub title: Color,
    pub muted: Color,
    pub warn: Color,
    pub err: Color,
    pub skeleton: Color,
}

impl BoardPalette {
    pub(crate) const fn for_theme(theme: ThemeMode) -> Self {
        let dark = matches!(theme, ThemeMode::Dark);
        Self {
            bg: if dark {
                Color::Rgb(15, 19, 26)
            } else {
                Color::Rgb(246, 248, 251)
            },
            card_bg: if dark {
                Color::Rgb(22, 27, 37)
            } else {
                Color::Rgb(255, 255, 255)
            },
            header_bg: if dark {
                Color::Rgb(30, 38, 52)
            } else {
                Color::Rgb(238, 242, 248)
            },
            border: if dark {
                Color::Rgb(48, 58, 76)
            } else {
                Color::Rgb(210, 218, 230)
            },
            focus: Color::Rgb(110, 168, 254),
            title: if dark {
                Color::Rgb(231, 236, 244)
            } else {
                Color::Rgb(24, 30, 42)
            },
            muted: if dark {
                Color::Rgb(148, 163, 184)
            } else {
                Color::Rgb(92, 104, 122)
            },
            warn: Color::Rgb(240, 184, 76),
            err: Color::Rgb(240, 111, 111),
            skeleton: if dark {
                Color::Rgb(38, 48, 65)
            } else {
                Color::Rgb(226, 232, 240)
            },
        }
    }
}

pub(crate) fn build_waiting_frame(vp_w: f64, vp_h: f64, pal: &BoardPalette) -> CompositeFrame {
    let box_w = (vp_w - 64.0).clamp(240.0, 620.0);
    let box_h = 136.0;
    let bx = (vp_w - box_w) * 0.5;
    let by = (vp_h - box_h) * 0.4;
    let mid_x = box_w.mul_add(0.5, bx);
    let chrome_under = vec![
        rect_shape(
            bx,
            by,
            box_w,
            box_h,
            Some(8.0),
            pal.card_bg,
            Some(pal.focus),
            1.5,
        ),
        text_shape(
            mid_x,
            by + 42.0,
            "Waiting for local `microscope run`...",
            15.0,
            600,
            false,
            Anchor::Middle,
            pal.title,
        ),
        text_shape(
            mid_x,
            by + 74.0,
            "Start `microscope run -- <cmd>` in another terminal to attach automatically.",
            12.0,
            400,
            false,
            Anchor::Middle,
            pal.muted,
        ),
        text_shape(
            mid_x,
            by + 102.0,
            "Watching $XDG_STATE_HOME/microscope/runs (survives restarts; press q to quit)",
            11.0,
            400,
            true,
            Anchor::Middle,
            pal.muted,
        ),
    ];
    CompositeFrame {
        logical_width: vp_w,
        logical_height: vp_h,
        background: pal.bg,
        chrome_under,
        panels: Vec::new(),
        chrome_over: Vec::new(),
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "emits card border, header, badge, skeleton/empty/error placeholder, hairline, and cached panel blit"
)]
pub(crate) fn push_card_chrome(
    card: &CardRect,
    slot: Option<&PanelSlot>,
    scroll_y: f64,
    vp_w: f64,
    vp_h: f64,
    key: RenderKey,
    pal: &BoardPalette,
    is_focused: bool,
    compare_prev: bool,
    hovered_time_ns: Option<i128>,
    panel_image: Option<Arc<RasterImage>>,
    panel_time_axis: Option<microscope_visual::TimeAxis>,
    chrome_under: &mut Vec<ResolvedShape>,
    composite_panels: &mut Vec<CompositePanel>,
    chrome_over: &mut Vec<ResolvedShape>,
) {
    let scale = f64::from(key.scale_x10) / 10.0;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "viewport backing dimensions fit i32"
    )]
    let viewport_right_px = (vp_w * scale).round() as i32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "viewport backing dimensions fit i32"
    )]
    let viewport_bottom_px = (vp_h * scale).round() as i32;

    let y0 = card.y - scroll_y;
    let body_y0 = card.body_y() - scroll_y;

    chrome_under.push(rect_shape(
        card.x,
        y0,
        card.width,
        card.height,
        Some(6.0),
        pal.card_bg,
        Some(pal.border),
        1.0,
    ));
    chrome_under.push(rect_shape(
        card.x,
        y0,
        card.width,
        CARD_HEADER_H,
        Some(6.0),
        pal.header_bg,
        None,
        0.0,
    ));

    if let Some(slot) = slot {
        if y0 + CARD_HEADER_H > 0.0 && y0 < vp_h {
            let header_mid_y = CARD_HEADER_H.mul_add(0.5, y0);
            let title = sanitize_terminal_text(&slot.spec.title);
            chrome_under.push(text_shape(
                card.x + 10.0,
                header_mid_y,
                &title,
                12.5,
                600,
                false,
                Anchor::Start,
                pal.title,
            ));

            let (badge, badge_col) = match &slot.state {
                PanelLoadState::Loading => ("loading...".to_owned(), pal.muted),
                PanelLoadState::Ready { stale: true, .. } => {
                    (format!("{} | stale", slot.spec.view.mark()), pal.warn)
                }
                PanelLoadState::Ready { stale: false, .. } => {
                    let suffix = if compare_prev && slot.spec.is_profile() {
                        "diff"
                    } else {
                        slot.spec.view.mark()
                    };
                    (format!("{suffix} ({}/12)", card.span), pal.muted)
                }
                PanelLoadState::Empty { stale } => (
                    if *stale {
                        "updating...".to_owned()
                    } else {
                        "no data".to_owned()
                    },
                    pal.muted,
                ),
                PanelLoadState::Error(_) => ("error".to_owned(), pal.err),
            };

            chrome_under.push(text_shape(
                card.x + card.width - 10.0,
                header_mid_y,
                &badge,
                10.5,
                400,
                true,
                Anchor::End,
                badge_col,
            ));
        }

        let opacity_u8 = match &slot.state {
            PanelLoadState::Ready { stale: true, .. } => 140u8,
            _ => 255u8,
        };

        let center_x = card.width.mul_add(0.5, card.x);
        let center_y = card.body_height.mul_add(0.5, body_y0);

        match &slot.state {
            PanelLoadState::Loading => {
                push_skeleton_bars(card, y0, body_y0, pal, chrome_under);
            }
            PanelLoadState::Empty { .. } => {
                chrome_under.push(text_shape(
                    center_x,
                    center_y,
                    "No data in selected window",
                    11.5,
                    400,
                    false,
                    Anchor::Middle,
                    pal.muted,
                ));
            }
            PanelLoadState::Error(msg) => {
                let short = sanitize_terminal_text(msg);
                let clipped: String = short.chars().take(72).collect();
                chrome_under.push(text_shape(
                    center_x,
                    center_y,
                    &clipped,
                    11.0,
                    400,
                    true,
                    Anchor::Middle,
                    pal.err,
                ));
            }
            PanelLoadState::Ready { .. } => {
                if let Some(img) = panel_image {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "card pixel coords fit i32"
                    )]
                    let x_px = ((card.x + 1.0) * scale).round() as i32;
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "card pixel coords fit i32"
                    )]
                    let y_px = (body_y0 * scale).round() as i32;
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "card pixel coords fit i32"
                    )]
                    let clip_right = ((card.x + card.width - 1.0) * scale).round() as i32;
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "card pixel coords fit i32"
                    )]
                    let clip_bottom = ((y0 + card.height - 1.0) * scale).round() as i32;
                    composite_panels.push(CompositePanel {
                        x_px,
                        y_px,
                        clip_left_px: x_px.clamp(0, viewport_right_px),
                        clip_top_px: y_px.clamp(0, viewport_bottom_px),
                        clip_right_px: clip_right.clamp(0, viewport_right_px),
                        clip_bottom_px: clip_bottom.clamp(0, viewport_bottom_px),
                        image: img,
                        opacity_u8,
                    });
                } else {
                    push_skeleton_bars(card, y0, body_y0, pal, chrome_under);
                }
            }
        }
    }

    if let (Some(t_ns), Some(axis)) = (hovered_time_ns, panel_time_axis)
        && axis.to_ns > axis.from_ns
        && t_ns >= axis.from_ns
        && t_ns <= axis.to_ns
    {
        #[expect(clippy::cast_precision_loss, reason = "ratio over axis span")]
        let frac =
            ((t_ns - axis.from_ns) as f64 / (axis.to_ns - axis.from_ns) as f64).clamp(0.0, 1.0);
        let hx = frac.mul_add(card.width - 2.0, card.x + 1.0);
        let top = body_y0.max(0.0);
        let bot = (y0 + card.height - 1.0).min(vp_h);
        if bot > top {
            chrome_over.push(ResolvedShape {
                body: ResolvedBody::Line {
                    x1: hx,
                    y1: top,
                    x2: hx,
                    y2: bot,
                },
                fill: Color::None,
                stroke: Some(pal.focus),
                stroke_width: 1.2,
                opacity: 0.85,
                dash: vec![4.0, 3.0],
                title: None,
                select: None,
            });
        }
    }

    if is_focused {
        chrome_over.push(rect_shape(
            card.x,
            y0,
            card.width,
            card.height,
            Some(6.0),
            Color::None,
            Some(pal.focus),
            2.0,
        ));
    }
}

fn push_skeleton_bars(
    card: &CardRect,
    y0: f64,
    body_y0: f64,
    pal: &BoardPalette,
    chrome_under: &mut Vec<ResolvedShape>,
) {
    let sk_x = card.x + 14.0;
    let sk_w = (card.width - 28.0).max(20.0);
    for row in 0..4 {
        let ry = f64::from(row).mul_add(24.0, body_y0 + 18.0);
        if ry + 12.0 < y0 + card.height - 8.0 {
            let frac = f64::from(row).mul_add(-0.14, 0.88);
            chrome_under.push(rect_shape(
                sk_x,
                ry,
                sk_w * frac,
                12.0,
                Some(3.0),
                pal.skeleton,
                None,
                0.0,
            ));
        }
    }
}

pub(crate) fn push_scrollbar(
    layout: &BoardLayout,
    scroll_y: f64,
    pal: &BoardPalette,
    chrome_over: &mut Vec<ResolvedShape>,
) {
    if layout.max_scroll_y <= 0.5 {
        return;
    }
    let track_x = layout.viewport_width - SCROLLBAR_GUTTER + 3.0;
    let track_y = 8.0;
    let track_h = (layout.viewport_height - 16.0).max(24.0);
    let thumb_h = ((layout.viewport_height / layout.canvas_height) * track_h).clamp(24.0, track_h);
    let frac = (scroll_y / layout.max_scroll_y).clamp(0.0, 1.0);
    let thumb_y = frac.mul_add(track_h - thumb_h, track_y);
    chrome_over.push(rect_shape(
        track_x,
        track_y,
        6.0,
        track_h,
        Some(3.0),
        pal.skeleton,
        None,
        0.0,
    ));
    chrome_over.push(rect_shape(
        track_x,
        thumb_y,
        6.0,
        thumb_h,
        Some(3.0),
        pal.focus,
        None,
        0.0,
    ));
}

#[expect(
    clippy::too_many_arguments,
    reason = "concise resolved rect builder for card chrome"
)]
const fn rect_shape(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radius: Option<f64>,
    fill: Color,
    stroke: Option<Color>,
    stroke_width: f64,
) -> ResolvedShape {
    ResolvedShape {
        body: ResolvedBody::Rect {
            x,
            y,
            width,
            height,
            radius,
        },
        fill,
        stroke,
        stroke_width,
        opacity: 1.0,
        dash: Vec::new(),
        title: None,
        select: None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "concise resolved text builder for card chrome"
)]
fn text_shape(
    x: f64,
    y: f64,
    text: &str,
    size: f64,
    weight: u16,
    mono: bool,
    anchor: Anchor,
    fill: Color,
) -> ResolvedShape {
    ResolvedShape {
        body: ResolvedBody::Text {
            x,
            y,
            text: text.to_owned(),
            size,
            weight,
            mono,
            anchor,
            middle_baseline: true,
        },
        fill,
        stroke: None,
        stroke_width: 0.0,
        opacity: 1.0,
        dash: Vec::new(),
        title: None,
        select: None,
    }
}

/// Inputs needed to render the 2-line plain-text dashboard status strip.
#[expect(
    clippy::struct_excessive_bools,
    reason = "status strip reflects independent UI mode flags"
)]
pub(crate) struct BoardStatusContext<'a> {
    pub title: &'a str,
    pub lifecycle: &'a RunLifecycle,
    pub layout: &'a BoardLayout,
    pub scroll_y: f64,
    pub window_label: String,
    pub ready_count: usize,
    pub total_count: usize,
    pub focus_summary: Option<String>,
    pub compare_prev: bool,
    pub refresh_paused: bool,
    pub search_mode: bool,
    pub search_query: &'a str,
    pub hovered_tooltip: Option<&'a str>,
    pub notice: Option<&'a str>,
    pub embedded_run: bool,
    pub stacks: Option<StacksArg>,
}

pub(crate) fn format_board_status_lines(ctx: &BoardStatusContext<'_>) -> (String, Option<String>) {
    let source_tag = match ctx.lifecycle {
        RunLifecycle::Waiting => "Waiting for local run".to_owned(),
        RunLifecycle::Live { run_id, .. } => format!("Live {run_id}"),
        RunLifecycle::Ended { run_id, .. } => format!("Ended {run_id} (DuckDB)"),
        RunLifecycle::Remote { .. } => "Remote".to_owned(),
    };

    let mut parts = vec![
        ctx.title.to_owned(),
        source_tag,
        ctx.layout.tier.label().to_owned(),
        ctx.window_label.clone(),
        format!("{}/{} ready", ctx.ready_count, ctx.total_count),
    ];
    if ctx.layout.max_scroll_y > 0.5 {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scroll percentage clamped to [0.0, 100.0]"
        )]
        let pct = ((ctx.scroll_y / ctx.layout.max_scroll_y).clamp(0.0, 1.0) * 100.0).round() as u32;
        parts.push(format!("scroll {pct}%"));
    }
    if let Some(focus_str) = &ctx.focus_summary {
        parts.push(format!("focus: {focus_str}"));
    }
    if let Some(stacks) = ctx.stacks {
        parts.push(format!("stacks: {}", stacks.label()));
    }
    if ctx.compare_prev {
        parts.push("DIFF vs prev".to_owned());
    }
    if ctx.refresh_paused {
        parts.push("PAUSED".to_owned());
    }
    let line1 = parts.join(" | ");

    let stacks_hint = if ctx.stacks.is_some() {
        " | s stacks"
    } else {
        ""
    };
    let line2 = if ctx.search_mode {
        format!(
            "Jump to panel: /{}_ (Enter select, Esc cancel)",
            ctx.search_query
        )
    } else if let Some(tip) = ctx.hovered_tooltip {
        tip.to_owned()
    } else if let Some(notice) = ctx.notice {
        notice.to_owned()
    } else if ctx.embedded_run {
        format!(
            "Wheel/j/k scroll | Tab focus | Enter expand | o output{stacks_hint} | c diff | Ctrl-C stop target | q quit"
        )
    } else {
        format!(
            "Wheel/j/k scroll | Tab focus | Enter expand | t window{stacks_hint} | Space pause | r refresh | c diff | q quit"
        )
    };

    (line1, Some(line2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_cache_enforces_48_mib_budget_with_lru_eviction() {
        let mut cache = PanelCache::new(1024);
        let mk_img = || {
            Arc::new(RasterImage {
                width: 16,
                height: 8,
                rgba: vec![255u8; 16 * 8 * 4],
            })
        };
        let empty_scene = ResolvedScene {
            width: 16.0,
            height: 8.0,
            background: Color::Rgb(0, 0, 0),
            caption: None,
            time_axis: None,
            bands: None,
            shapes: Vec::new(),
        };
        let mk_key = |idx: usize| PanelCacheKey {
            panel_idx: idx,
            width_px: 16,
            height_px: 8,
            scale_x10: 10,
            dark_theme: true,
            data_rev: 1,
            focus_rev: 0,
            compare_prev: false,
            stacks: StacksArg::Code,
        };
        cache.insert(mk_key(0), mk_img(), empty_scene.clone(), Vec::new());
        cache.insert(mk_key(1), mk_img(), empty_scene.clone(), Vec::new());
        assert_eq!(cache.total_bytes(), 1024);
        assert!(cache.get(&mk_key(0)).is_some());
        cache.insert(mk_key(2), mk_img(), empty_scene, Vec::new());
        assert!(cache.total_bytes() <= 1024);
        assert!(cache.get(&mk_key(0)).is_some());
        assert!(cache.get(&mk_key(1)).is_none());
        assert!(cache.get(&mk_key(2)).is_some());
    }
}
