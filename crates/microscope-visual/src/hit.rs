//! Exact hit-testing over [`ResolvedScene`] matching browser `Band` binary search
//! and `Canvas2D` reverse-paint-order pointer geometry.

use crate::scene::{PathCmd, ResolvedBody, ResolvedScene, ResolvedShape};
use crate::{Anchor, Band, Color};

/// Minimum logical stroke hit width in drawing coordinates (matches `canvas.ts`).
pub const MIN_STROKE_HIT_WIDTH: f64 = 6.0;

/// Maximum flattened segments inspected per path hit test.
const MAX_HIT_PATH_SEGMENTS: usize = 65_536;

/// Distinguishes dashboard [`Band`] hits from general shape hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitKind {
    Band {
        band_index: usize,
        span_index: usize,
        row_index: usize,
    },
    Shape {
        shape_index: usize,
        cell: Option<(u32, u32)>,
    },
}

/// Result of resolving pointer coordinates `(x, y)` against a [`ResolvedScene`].
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub kind: HitKind,
    pub select: Option<String>,
    pub title: Option<String>,
    pub bounds: Option<[f64; 4]>,
}

/// Resolves logical drawing coordinates `(x, y)` against `scene`.
///
/// When `scene.bands` is present, uses O(log B + log S) binary search over bands
/// and spans. Otherwise walks `scene.shapes` in reverse paint order (including
/// inside `ResolvedBody::Layer`), applying `max(stroke_width, 6.0)` stroke hit
/// slop, transparent hit-target inclusion (`Color::Transparent`), and
/// `ShapeBody::Image` cell `(col, row)` indexing.
#[must_use]
pub fn hit_at(scene: &ResolvedScene, x: f64, y: f64) -> Option<Hit> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    if let Some(bands) = &scene.bands {
        return hit_bands(bands, x, y);
    }
    hit_shapes_rev(&scene.shapes, x, y, &mut 0)
}

/// Maps `ArrowUp` or `ArrowDown` to the nearest horizontal span in the adjacent band.
///
/// Chooses the span in `band_idx - 1` (`up = true`) or `band_idx + 1` (`up = false`)
/// whose horizontal center `(left + right) / 2` is nearest the current span's center.
#[must_use]
pub fn navigate_band_vertical(
    bands: &[Band],
    band_idx: usize,
    span_idx: usize,
    up: bool,
) -> Option<(usize, usize)> {
    let cur_band = bands.get(band_idx)?;
    let cur_span = cur_band.spans.get(span_idx)?;
    let target_band_idx = if up {
        band_idx.checked_sub(1)?
    } else {
        let next = band_idx.checked_add(1)?;
        if next < bands.len() {
            next
        } else {
            return None;
        }
    };
    let target_band = bands.get(target_band_idx)?;
    if target_band.spans.is_empty() {
        return None;
    }
    let center = f64::midpoint(cur_span.0, cur_span.1);
    let spans = &target_band.spans;
    // Matches web/src/visualize/selection.ts `nearest`: distance from `center` to
    // the span interval [left, right] (0 when enclosed, else gap to nearest edge).
    let next = spans.partition_point(|s| s.1 <= center);
    if next < spans.len() && center >= spans[next].0 {
        return Some((target_band_idx, next));
    }
    let best_idx = match (next.checked_sub(1), spans.get(next)) {
        (Some(prev_idx), Some(next_span)) => {
            let prev_dist = (center - spans[prev_idx].1).max(0.0);
            let next_dist = (next_span.0 - center).max(0.0);
            if prev_dist <= next_dist {
                prev_idx
            } else {
                next
            }
        }
        (Some(prev_idx), None) => prev_idx,
        (None, Some(_)) => next,
        (None, None) => return None,
    };
    Some((target_band_idx, best_idx))
}

/// Formats the canonical image pixel tooltip matching `web/src/visualize/draw.ts`.
#[must_use]
pub fn pixel_tooltip(title: Option<&str>, col: u32, row: u32) -> String {
    match title {
        Some(t) if !t.is_empty() => format!("{t}: column {col}, row {row}"),
        _ => format!("column {col}, row {row}"),
    }
}

fn hit_bands(bands: &[Band], x: f64, y: f64) -> Option<Hit> {
    let band_idx = bands.partition_point(|b| b.end <= y);
    let band = bands.get(band_idx)?;
    if y < band.top || y >= band.end {
        return None;
    }
    let span_idx = band.spans.partition_point(|s| s.1 <= x);
    let span = band.spans.get(span_idx)?;
    if x < span.0 || x >= span.1 {
        return None;
    }
    Some(Hit {
        kind: HitKind::Band {
            band_index: band_idx,
            span_index: span_idx,
            row_index: span.2,
        },
        select: Some(format!("rows[{}]", span.2)),
        title: None,
        bounds: Some([span.0, band.top, span.1, band.end]),
    })
}

fn hit_shapes_rev(shapes: &[ResolvedShape], x: f64, y: f64, counter: &mut usize) -> Option<Hit> {
    let total_before = *counter;
    let mut leaves = Vec::new();
    collect_leaf_refs(shapes, &mut leaves, counter);
    for (idx, shape) in leaves.into_iter().enumerate().rev() {
        if let Some(hit) = test_shape(shape, total_before + idx, x, y) {
            return Some(hit);
        }
    }
    None
}

fn collect_leaf_refs<'a>(
    shapes: &'a [ResolvedShape],
    out: &mut Vec<&'a ResolvedShape>,
    counter: &mut usize,
) {
    for shape in shapes {
        if let ResolvedBody::Layer { shapes: inner, .. } = &shape.body {
            collect_leaf_refs(inner, out, counter);
        } else {
            out.push(shape);
            *counter += 1;
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "handles all 9 resolved shape variants in one dispatch"
)]
fn test_shape(shape: &ResolvedShape, shape_index: usize, x: f64, y: f64) -> Option<Hit> {
    if shape.title.is_none() && shape.select.is_none() {
        return None;
    }
    let has_fill = shape.fill != Color::None;
    let has_stroke = shape.stroke.is_some_and(|c| c != Color::None)
        && shape.stroke_width.is_finite()
        && shape.stroke_width > 0.0;
    // Stroke-only shapes widen thin strokes to at least 6px for pointer accessibility;
    // filled shapes keep their actual stroke width so neighboring stroked cells don't bleed.
    let stroke_half = if has_stroke {
        if has_fill {
            shape.stroke_width * 0.5
        } else {
            shape.stroke_width.max(MIN_STROKE_HIT_WIDTH) * 0.5
        }
    } else {
        0.0
    };

    match &shape.body {
        ResolvedBody::Layer { .. } => None,
        ResolvedBody::Rect {
            x: rx,
            y: ry,
            width,
            height,
            radius,
        } => {
            if !has_fill && !has_stroke {
                return None;
            }
            if *width <= 0.0 || *height <= 0.0 {
                return None;
            }
            let r = radius.unwrap_or(0.0).clamp(0.0, width.min(*height) * 0.5);
            let hit = (has_fill && point_in_rounded_rect(x, y, *rx, *ry, *width, *height, r))
                || (stroke_half > 0.0
                    && dist_to_rounded_rect_edge(x, y, *rx, *ry, *width, *height, r)
                        <= stroke_half);
            hit.then(|| Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: None,
                },
                select: shape.select.clone(),
                title: shape.title.clone(),
                bounds: Some([*rx, *ry, rx + width, ry + height]),
            })
        }
        ResolvedBody::Circle { x: cx, y: cy, r } => {
            if (!has_fill && !has_stroke) || *r < 0.0 {
                return None;
            }
            let dist = (x - cx).hypot(y - cy);
            let hit =
                (has_fill && dist <= *r) || (stroke_half > 0.0 && (dist - *r).abs() <= stroke_half);
            hit.then(|| Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: None,
                },
                select: shape.select.clone(),
                title: shape.title.clone(),
                bounds: Some([cx - r, cy - r, cx + r, cy + r]),
            })
        }
        ResolvedBody::Line { x1, y1, x2, y2 } => {
            if stroke_half <= 0.0 {
                return None;
            }
            let dist = dist_to_segment(x, y, *x1, *y1, *x2, *y2);
            (dist <= stroke_half).then(|| Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: None,
                },
                select: shape.select.clone(),
                title: shape.title.clone(),
                bounds: Some([x1.min(*x2), y1.min(*y2), x1.max(*x2), y1.max(*y2)]),
            })
        }
        ResolvedBody::Polyline { points } => {
            let pairs = points.as_chunks::<2>().0;
            if stroke_half <= 0.0 || pairs.len() < 2 {
                return None;
            }
            let mut min_dist = f64::INFINITY;
            let mut min_x = f64::INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for pair in pairs {
                min_x = min_x.min(pair[0]);
                min_y = min_y.min(pair[1]);
                max_x = max_x.max(pair[0]);
                max_y = max_y.max(pair[1]);
            }
            if x < min_x - stroke_half
                || x > max_x + stroke_half
                || y < min_y - stroke_half
                || y > max_y + stroke_half
            {
                return None;
            }
            for seg in pairs.windows(2) {
                let d = dist_to_segment(x, y, seg[0][0], seg[0][1], seg[1][0], seg[1][1]);
                min_dist = min_dist.min(d);
            }
            (min_dist <= stroke_half).then(|| Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: None,
                },
                select: shape.select.clone(),
                title: shape.title.clone(),
                bounds: Some([min_x, min_y, max_x, max_y]),
            })
        }
        ResolvedBody::Polygon { points } => {
            if (!has_fill && !has_stroke) || points.len() < 6 {
                return None;
            }
            let mut min_x = f64::INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for pair in points.as_chunks::<2>().0 {
                min_x = min_x.min(pair[0]);
                min_y = min_y.min(pair[1]);
                max_x = max_x.max(pair[0]);
                max_y = max_y.max(pair[1]);
            }
            if x < min_x - stroke_half
                || x > max_x + stroke_half
                || y < min_y - stroke_half
                || y > max_y + stroke_half
            {
                return None;
            }
            let hit = (has_fill && point_in_polygon(x, y, points))
                || (stroke_half > 0.0 && dist_to_closed_polygon(x, y, points) <= stroke_half);
            hit.then(|| Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: None,
                },
                select: shape.select.clone(),
                title: shape.title.clone(),
                bounds: Some([min_x, min_y, max_x, max_y]),
            })
        }
        ResolvedBody::Path { commands, .. } => {
            if !has_fill && !has_stroke {
                return None;
            }
            let (hit, bounds) = test_path(commands, x, y, has_fill, stroke_half);
            hit.then(|| Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: None,
                },
                select: shape.select.clone(),
                title: shape.title.clone(),
                bounds,
            })
        }
        ResolvedBody::Text {
            x: tx,
            y: ty,
            text,
            size,
            weight,
            mono,
            anchor,
            middle_baseline,
        } => {
            if !has_fill && !has_stroke {
                return None;
            }
            let [x0, y0, x1, y1] = measure_text_bounds(
                *tx,
                *ty,
                text,
                *size,
                *weight,
                *mono,
                *anchor,
                *middle_baseline,
            );
            let hit = x >= x0 && x <= x1 && y >= y0 && y <= y1;
            hit.then(|| Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: None,
                },
                select: shape.select.clone(),
                title: shape.title.clone(),
                bounds: Some([x0, y0, x1, y1]),
            })
        }
        ResolvedBody::Image {
            x: ix,
            y: iy,
            width,
            height,
            columns,
            rows,
            ..
        } => {
            if *width <= 0.0 || *height <= 0.0 || *columns == 0 || *rows == 0 {
                return None;
            }
            if x < *ix || x > ix + width || y < *iy || y > iy + height {
                return None;
            }
            let col = pixel_index(x - ix, *width, *columns);
            let row = pixel_index(y - iy, *height, *rows);
            Some(Hit {
                kind: HitKind::Shape {
                    shape_index,
                    cell: Some((col, row)),
                },
                select: shape.select.clone(),
                title: Some(pixel_tooltip(shape.title.as_deref(), col, row)),
                bounds: Some([*ix, *iy, ix + width, iy + height]),
            })
        }
    }
}

#[must_use]
fn pixel_index(offset: f64, size: f64, count: u32) -> u32 {
    if count <= 1 || size <= 0.0 {
        return 0;
    }
    let ratio = (offset / size).clamp(0.0, 1.0);
    let raw = (ratio * f64::from(count)).floor();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "raw is clamped to [0, count]"
    )]
    let idx = raw as u32;
    idx.min(count - 1)
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches ShapeBody::Text fields directly"
)]
fn measure_text_bounds(
    x: f64,
    y: f64,
    text: &str,
    size: f64,
    weight: u16,
    mono: bool,
    anchor: Anchor,
    middle_baseline: bool,
) -> [f64; 4] {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::raster::measure_text_bounds(x, y, text, size, weight, mono, anchor, middle_baseline)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = weight;
        let char_ratio = if mono { 0.6 } else { 0.56 };
        #[expect(clippy::cast_precision_loss, reason = "text length fits in f64")]
        let w = (text.chars().count() as f64) * size * char_ratio;
        let x0 = match anchor {
            Anchor::Start => x,
            Anchor::Middle => x - w * 0.5,
            Anchor::End => x - w,
        };
        let (ascent, descent) = if middle_baseline {
            (size * 0.5, size * 0.5)
        } else {
            (size * 0.8, size * 0.2)
        };
        [x0, y - ascent, x0 + w, y + descent]
    }
}

fn point_in_rounded_rect(
    px: f64,
    py: f64,
    rx: f64,
    ry: f64,
    width: f64,
    height: f64,
    radius: f64,
) -> bool {
    if px < rx || px > rx + width || py < ry || py > ry + height {
        return false;
    }
    if radius <= 0.0 {
        return true;
    }
    let left = rx + radius;
    let right = rx + width - radius;
    let top = ry + radius;
    let bottom = ry + height - radius;
    let cx = if px < left {
        left
    } else if px > right {
        right
    } else {
        return true;
    };
    let cy = if py < top {
        top
    } else if py > bottom {
        bottom
    } else {
        return true;
    };
    (px - cx).hypot(py - cy) <= radius
}

fn dist_to_rounded_rect_edge(
    px: f64,
    py: f64,
    rx: f64,
    ry: f64,
    width: f64,
    height: f64,
    radius: f64,
) -> f64 {
    // Signed distance function to a rounded box (exact Euclidean distance to boundary).
    let half_w = width * 0.5;
    let half_h = height * 0.5;
    let cx = rx + half_w;
    let cy = ry + half_h;
    let qx = (px - cx).abs() - (half_w - radius);
    let qy = (py - cy).abs() - (half_h - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    (outside + inside - radius).abs()
}

fn dist_to_segment(px: f64, py: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len_sq = dx.mul_add(dx, dy * dy);
    if len_sq <= f64::EPSILON * f64::EPSILON {
        return (px - x1).hypot(py - y1);
    }
    let t = (px - x1).mul_add(dx, (py - y1) * dy) / len_sq;
    let t = t.clamp(0.0, 1.0);
    let proj_x = t.mul_add(dx, x1);
    let proj_y = t.mul_add(dy, y1);
    (px - proj_x).hypot(py - proj_y)
}

fn winding_edge(px: f64, py: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> i32 {
    if y1 <= py {
        if y2 > py && cross(x1, y1, x2, y2, px, py) > 0.0 {
            return 1;
        }
    } else if y2 <= py && cross(x1, y1, x2, y2, px, py) < 0.0 {
        return -1;
    }
    0
}

fn cross(x1: f64, y1: f64, x2: f64, y2: f64, px: f64, py: f64) -> f64 {
    (x2 - x1).mul_add(py - y1, -((px - x1) * (y2 - y1)))
}

fn point_in_polygon(px: f64, py: f64, points: &[f64]) -> bool {
    let n = points.len() / 2;
    if n < 3 {
        return false;
    }
    let mut wn = 0i32;
    for i in 0..n {
        let j = (i + 1) % n;
        wn += winding_edge(
            px,
            py,
            points[i * 2],
            points[i * 2 + 1],
            points[j * 2],
            points[j * 2 + 1],
        );
    }
    wn != 0
}

fn dist_to_closed_polygon(px: f64, py: f64, points: &[f64]) -> f64 {
    let n = points.len() / 2;
    let mut min_dist = f64::INFINITY;
    for i in 0..n {
        let j = (i + 1) % n;
        let d = dist_to_segment(
            px,
            py,
            points[i * 2],
            points[i * 2 + 1],
            points[j * 2],
            points[j * 2 + 1],
        );
        min_dist = min_dist.min(d);
    }
    min_dist
}

struct PathHitAcc {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    wn: i32,
    min_dist: f64,
    seg_count: usize,
    px: f64,
    py: f64,
    has_fill: bool,
    stroke_half: f64,
}

impl PathHitAcc {
    const fn include_point(&mut self, x: f64, y: f64) {
        self.min_x = self.min_x.min(x);
        self.min_y = self.min_y.min(y);
        self.max_x = self.max_x.max(x);
        self.max_y = self.max_y.max(y);
    }

    fn push_seg(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, stroked: bool) {
        if self.seg_count >= MAX_HIT_PATH_SEGMENTS {
            return;
        }
        self.seg_count += 1;
        self.include_point(x1, y1);
        self.include_point(x2, y2);
        if self.has_fill {
            self.wn += winding_edge(self.px, self.py, x1, y1, x2, y2);
        }
        if stroked && self.stroke_half > 0.0 {
            self.min_dist = self
                .min_dist
                .min(dist_to_segment(self.px, self.py, x1, y1, x2, y2));
        }
    }
}

fn test_path(
    commands: &[PathCmd],
    px: f64,
    py: f64,
    has_fill: bool,
    stroke_half: f64,
) -> (bool, Option<[f64; 4]>) {
    let mut acc = PathHitAcc {
        min_x: f64::INFINITY,
        min_y: f64::INFINITY,
        max_x: f64::NEG_INFINITY,
        max_y: f64::NEG_INFINITY,
        wn: 0,
        min_dist: f64::INFINITY,
        seg_count: 0,
        px,
        py,
        has_fill,
        stroke_half,
    };

    let mut cur = (0.0_f64, 0.0_f64);
    let mut start = (0.0_f64, 0.0_f64);
    let mut in_subpath = false;

    for &cmd in commands {
        match cmd {
            PathCmd::MoveTo(x, y) => {
                if in_subpath
                    && has_fill
                    && ((cur.0 - start.0).abs() > f64::EPSILON
                        || (cur.1 - start.1).abs() > f64::EPSILON)
                {
                    acc.push_seg(cur.0, cur.1, start.0, start.1, false);
                }
                cur = (x, y);
                start = (x, y);
                in_subpath = true;
                acc.include_point(x, y);
            }
            PathCmd::LineTo(x, y) => {
                acc.push_seg(cur.0, cur.1, x, y, true);
                cur = (x, y);
            }
            PathCmd::QuadTo(qx, qy, x, y) => {
                let steps = curve_steps(cur.0, cur.1, qx, qy, x, y);
                let mut prev = cur;
                for i in 1..=steps {
                    #[expect(clippy::cast_precision_loss, reason = "steps <= 32")]
                    let t = i as f64 / steps as f64;
                    let mt = 1.0 - t;
                    let nx = (mt * mt).mul_add(cur.0, (2.0 * mt * t).mul_add(qx, t * t * x));
                    let ny = (mt * mt).mul_add(cur.1, (2.0 * mt * t).mul_add(qy, t * t * y));
                    acc.push_seg(prev.0, prev.1, nx, ny, true);
                    prev = (nx, ny);
                }
                cur = (x, y);
            }
            PathCmd::CubicTo(x1, y1, x2, y2, x, y) => {
                let steps = cubic_steps(cur.0, cur.1, x1, y1, x2, y2, x, y);
                let mut prev = cur;
                for i in 1..=steps {
                    #[expect(clippy::cast_precision_loss, reason = "steps <= 32")]
                    let t = i as f64 / steps as f64;
                    let mt = 1.0 - t;
                    let c0 = mt * mt * mt;
                    let c1 = 3.0 * mt * mt * t;
                    let c2 = 3.0 * mt * t * t;
                    let c3 = t * t * t;
                    let nx = c0.mul_add(cur.0, c1.mul_add(x1, c2.mul_add(x2, c3 * x)));
                    let ny = c0.mul_add(cur.1, c1.mul_add(y1, c2.mul_add(y2, c3 * y)));
                    acc.push_seg(prev.0, prev.1, nx, ny, true);
                    prev = (nx, ny);
                }
                cur = (x, y);
            }
            PathCmd::Close => {
                if in_subpath {
                    acc.push_seg(cur.0, cur.1, start.0, start.1, true);
                    cur = start;
                    in_subpath = false;
                }
            }
        }
    }
    if in_subpath
        && has_fill
        && ((cur.0 - start.0).abs() > f64::EPSILON || (cur.1 - start.1).abs() > f64::EPSILON)
    {
        acc.push_seg(cur.0, cur.1, start.0, start.1, false);
    }

    let bounds = if acc.min_x.is_finite() {
        Some([acc.min_x, acc.min_y, acc.max_x, acc.max_y])
    } else {
        None
    };
    let hit = (has_fill && acc.wn != 0) || (stroke_half > 0.0 && acc.min_dist <= stroke_half);
    (hit, bounds)
}

fn curve_steps(x0: f64, y0: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> usize {
    let chord = (x2 - x0).hypot(y2 - y0);
    let poly = (x1 - x0).hypot(y1 - y0) + (x2 - x1).hypot(y2 - y1);
    let dev = (poly - chord).max(0.0);
    if !dev.is_finite() || dev <= 0.1 {
        return 4;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped positive curve subdivision count"
    )]
    let steps = (dev.sqrt() * 4.0).ceil().clamp(4.0, 32.0) as usize;
    steps
}

#[expect(clippy::too_many_arguments, reason = "4 cubic Bezier control points")]
fn cubic_steps(x0: f64, y0: f64, x1: f64, y1: f64, x2: f64, y2: f64, x3: f64, y3: f64) -> usize {
    let chord = (x3 - x0).hypot(y3 - y0);
    let poly = (x1 - x0).hypot(y1 - y0) + (x2 - x1).hypot(y2 - y1) + (x3 - x2).hypot(y3 - y2);
    let dev = (poly - chord).max(0.0);
    if !dev.is_finite() || dev <= 0.1 {
        return 4;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped positive curve subdivision count"
    )]
    let steps = (dev.sqrt() * 4.0).ceil().clamp(4.0, 32.0) as usize;
    steps
}
