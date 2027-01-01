//! Pure responsive 12-column virtual canvas layout engine for terminal dashboards.
//!
//! Supports `>= 960 px` full 12-col, `640..960 px` 2-col clamp, and `< 640 px`
//! single-column stack with web-parity panel heights and viewport culling.

use microscope_visual::project::Projection;

use super::dashboard::DashboardPanelSpec;

pub const BOARD_PAD: f64 = 12.0;
pub const CARD_GAP: f64 = 12.0;
pub const SCROLLBAR_GUTTER: f64 = 12.0;
pub const CARD_HEADER_H: f64 = 30.0;
pub const DEFAULT_PANEL_H: f64 = 216.0;
pub const DEFAULT_FLAME_H: f64 = 480.0;
pub const MIN_CARD_INNER_W: f64 = 180.0;

/// Responsive column tier selected from the terminal viewport's logical width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutTier {
    /// `>= 960` logical px: full 12-column web grid.
    Grid12,
    /// `640..960` logical px: panels `<= 6` map to half width, `>= 7` to full width.
    Clamp2,
    /// `< 640` logical px: single-column vertical stack.
    Stack1,
}

impl LayoutTier {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Grid12 => "12-col",
            Self::Clamp2 => "2-col",
            Self::Stack1 => "1-col",
        }
    }
}

/// Positioned card geometry on the virtual dashboard canvas (in logical CSS pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardRect {
    pub panel_idx: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub header_height: f64,
    pub body_height: f64,
    pub span: u32,
}

impl CardRect {
    #[must_use]
    pub fn body_y(&self) -> f64 {
        self.y + self.header_height
    }

    #[must_use]
    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }
}

/// Complete virtual canvas layout for one dashboard at one viewport size.
#[derive(Clone, Debug, PartialEq)]
pub struct BoardLayout {
    pub tier: LayoutTier,
    pub cards: Vec<CardRect>,
    pub canvas_height: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
    pub max_scroll_y: f64,
}

impl BoardLayout {
    /// Yields only cards intersecting the visible viewport `[scroll_y, scroll_y + viewport_height)`.
    pub fn visible_cards(&self, scroll_y: f64) -> impl Iterator<Item = &CardRect> {
        let top = scroll_y.clamp(0.0, self.max_scroll_y);
        let bottom = top + self.viewport_height;
        self.cards
            .iter()
            .filter(move |card| card.bottom() > top && card.y < bottom)
    }

    /// Maps a viewport logical coordinate `(vx, vy)` to the hit card and its
    /// body-local coordinates `(body_x, body_y)` (negative `body_y` means header hit).
    #[must_use]
    pub fn card_at(&self, vx: f64, vy: f64, scroll_y: f64) -> Option<(&CardRect, f64, f64)> {
        let scroll = scroll_y.clamp(0.0, self.max_scroll_y);
        let cy = vy + scroll;
        self.cards.iter().find_map(|card| {
            let in_x = vx >= card.x && vx < card.x + card.width;
            let in_y = cy >= card.y && cy < card.bottom();
            (in_x && in_y).then(|| (card, vx - card.x, cy - card.body_y()))
        })
    }

    /// Adjusts `scroll_y` minimally so `panel_idx` is visible in the viewport.
    #[must_use]
    pub fn scroll_to_card(&self, current_scroll: f64, panel_idx: usize) -> f64 {
        let Some(card) = self.cards.iter().find(|c| c.panel_idx == panel_idx) else {
            return current_scroll.clamp(0.0, self.max_scroll_y);
        };
        let mut next = current_scroll.clamp(0.0, self.max_scroll_y);
        if card.y < next + BOARD_PAD {
            next = (card.y - BOARD_PAD).max(0.0);
        } else if card.bottom() > next + self.viewport_height - BOARD_PAD {
            if BOARD_PAD.mul_add(2.0, card.height) >= self.viewport_height {
                next = (card.y - BOARD_PAD).max(0.0);
            } else {
                next = (card.bottom() + BOARD_PAD - self.viewport_height).max(0.0);
            }
        }
        next.clamp(0.0, self.max_scroll_y)
    }
}

/// Computes the responsive 12-column / 2-column / 1-column virtual canvas layout.
#[must_use]
pub fn layout_board(
    panels: &[DashboardPanelSpec],
    viewport_width: f64,
    viewport_height: f64,
) -> BoardLayout {
    let vp_w = viewport_width.max(240.0);
    let vp_h = viewport_height.max(160.0);
    let tier = if vp_w >= 960.0 {
        LayoutTier::Grid12
    } else if vp_w >= 640.0 {
        LayoutTier::Clamp2
    } else {
        LayoutTier::Stack1
    };

    let inner_w = (BOARD_PAD.mul_add(-2.0, vp_w) - SCROLLBAR_GUTTER).max(MIN_CARD_INNER_W);
    let col_w = (CARD_GAP.mul_add(-11.0, inner_w) / 12.0).max(1.0);

    let effective_spans: Vec<u32> = panels
        .iter()
        .map(|p| {
            let declared = p.width.clamp(1, 12);
            let mut span = match tier {
                LayoutTier::Grid12 => declared,
                LayoutTier::Clamp2 => {
                    if declared <= 6 {
                        6
                    } else {
                        12
                    }
                }
                LayoutTier::Stack1 => 12,
            };
            while span < 12 {
                let w = f64::from(span).mul_add(col_w, f64::from(span - 1) * CARD_GAP);
                if w >= MIN_CARD_INNER_W {
                    break;
                }
                span += 1;
            }
            span
        })
        .collect();

    let all_profile = !panels.is_empty() && panels.iter().all(DashboardPanelSpec::is_profile);
    let total_span: u32 = effective_spans.iter().copied().sum();
    let single_row_profile = all_profile && total_span <= 12;

    let mut cards = Vec::with_capacity(panels.len());
    let mut col: u32 = 0;
    let mut y = BOARD_PAD;
    let mut row_h: f64 = 0.0;

    for (idx, panel) in panels.iter().enumerate() {
        let span = effective_spans[idx];
        if col > 0 && col + span > 12 {
            y += row_h + CARD_GAP;
            col = 0;
            row_h = 0.0;
        }
        let x = f64::from(col).mul_add(col_w + CARD_GAP, BOARD_PAD);
        let width = f64::from(span)
            .mul_add(col_w, f64::from(span - 1) * CARD_GAP)
            .min(BOARD_PAD + inner_w - x)
            .max(1.0);
        let body_height = auto_panel_height(panel, single_row_profile, vp_h);
        let height = CARD_HEADER_H + body_height;
        cards.push(CardRect {
            panel_idx: idx,
            x,
            y,
            width,
            height,
            header_height: CARD_HEADER_H,
            body_height,
            span,
        });
        col += span;
        row_h = row_h.max(height);
    }

    let canvas_height = if cards.is_empty() {
        vp_h
    } else {
        (y + row_h + BOARD_PAD).max(vp_h)
    };
    let max_scroll_y = (canvas_height - vp_h).max(0.0);

    BoardLayout {
        tier,
        cards,
        canvas_height,
        viewport_width: vp_w,
        viewport_height: vp_h,
        max_scroll_y,
    }
}

fn auto_panel_height(panel: &DashboardPanelSpec, single_row_profile: bool, viewport_h: f64) -> f64 {
    if let Some(explicit) = panel.view.panel_height() {
        return explicit;
    }
    if single_row_profile {
        return (BOARD_PAD.mul_add(-2.0, viewport_h) - CARD_HEADER_H).clamp(360.0, 960.0);
    }
    let is_flame = Projection::parse(panel.view.mark()).is_some_and(Projection::is_flame);
    if is_flame {
        DEFAULT_FLAME_H
    } else {
        DEFAULT_PANEL_H
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::telemetry_cli::dashboard::{ViewObject, ViewSpec, load_service_health_dashboard};

    fn make_panel(
        id: usize,
        width: u32,
        height: Option<f64>,
        is_profile: bool,
    ) -> DashboardPanelSpec {
        let view = height.map_or_else(
            || ViewSpec::Short(if is_profile { "flame" } else { "bars" }.to_owned()),
            |h| {
                ViewSpec::Full(ViewObject {
                    mark: if is_profile { "flame" } else { "bars" }.to_owned(),
                    digest: None,
                    fields: std::collections::BTreeMap::new(),
                    panel_height: Some(h),
                    focus: None,
                    explorer: None,
                    extra: std::collections::BTreeMap::new(),
                })
            },
        );
        DashboardPanelSpec {
            id: format!("p{id}"),
            title: format!("Panel {id}"),
            width,
            sql: (!is_profile).then(|| "SELECT ts, count(*) AS value FROM spans".to_owned()),
            profile: is_profile.then(|| "cpu".to_owned()),
            view,
        }
    }

    #[test]
    fn service_health_reflows_across_desktop_laptop_split_and_narrow() {
        let spec = load_service_health_dashboard().expect("service-health");
        let big = layout_board(&spec.panels, 2160.0, 1188.0);
        assert_eq!(big.tier, LayoutTier::Grid12);
        assert!((big.cards[0].y - big.cards[1].y).abs() < 0.01);

        let split = layout_board(&spec.panels, 828.0, 576.0);
        assert_eq!(split.tier, LayoutTier::Clamp2);
        assert_eq!(split.cards[4].span, 6);
        assert_eq!(split.cards[5].span, 12);

        let narrow = layout_board(&spec.panels, 594.0, 540.0);
        assert_eq!(narrow.tier, LayoutTier::Stack1);
        assert!(narrow.cards.iter().all(|c| c.span == 12));
    }

    proptest! {
        #[test]
        fn prop_layout_board_never_overlaps_stays_in_bounds_and_culls_accurately(
            specs in prop::collection::vec(
                (1_u32..=12, prop::option::of(120.0_f64..=1200.0), any::<bool>()),
                1..=24
            ),
            vp_w in 320.0_f64..=4096.0,
            vp_h in 200.0_f64..=2160.0,
            scroll_frac in 0.0_f64..=1.0,
        ) {
            let panels: Vec<DashboardPanelSpec> = specs
                .into_iter()
                .enumerate()
                .map(|(i, (w, h, prof))| make_panel(i, w, h, prof))
                .collect();
            let layout = layout_board(&panels, vp_w, vp_h);
            prop_assert_eq!(layout.cards.len(), panels.len());
            let max_x = vp_w - SCROLLBAR_GUTTER + 0.5;
            for (i, a) in layout.cards.iter().enumerate() {
                prop_assert!(a.x >= 0.0 && a.width > 0.0 && a.x + a.width <= max_x);
                prop_assert!(a.y >= 0.0 && a.height > CARD_HEADER_H);
                prop_assert!(a.bottom() <= layout.canvas_height + 0.5);
                for b in &layout.cards[i + 1..] {
                    let sep_x = a.x + a.width <= b.x + 0.01 || b.x + b.width <= a.x + 0.01;
                    let sep_y = a.bottom() <= b.y + 0.01 || b.bottom() <= a.y + 0.01;
                    prop_assert!(sep_x || sep_y, "cards overlapped: {a:?} vs {b:?}");
                    prop_assert!(b.y + 0.01 >= a.y, "non-monotonic reading order");
                }
            }
            let scroll = scroll_frac * layout.max_scroll_y;
            let vis: Vec<usize> = layout.visible_cards(scroll).map(|c| c.panel_idx).collect();
            for c in &layout.cards {
                let expected = c.bottom() > scroll && c.y < scroll + vp_h;
                prop_assert_eq!(vis.contains(&c.panel_idx), expected);
            }
            let target_idx = layout.cards.len() - 1;
            let snapped = layout.scroll_to_card(scroll, target_idx);
            prop_assert!(snapped >= 0.0 && snapped <= layout.max_scroll_y + 0.01);
            prop_assert!(layout.visible_cards(snapped).any(|c| c.panel_idx == target_idx));
        }
    }
}
