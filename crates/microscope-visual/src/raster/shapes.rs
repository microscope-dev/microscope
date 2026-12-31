//! Shape rasterization over [`ResolvedScene`] using `tiny-skia 0.12`.

use tiny_skia::{
    BlendMode, FillRule, FilterQuality, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap,
    PixmapPaint, Rect, Stroke, StrokeDash, Transform,
};

use crate::raster::text::TextCache;
use crate::scene::{PathCmd, ResolvedBody, ResolvedShape};
use crate::{Color, Error};

/// Cubic Bezier approximation constant for a 90-degree circular arc: `4/3 * (sqrt(2) - 1)`.
const KAPPA: f32 = 0.552_284_8;
/// Maximum logical coordinate magnitude accepted by non-path painters (prevents `f32`/dash overflow).
const MAX_COORD: f64 = 1e6;
/// Maximum logical stroke width passed to `tiny-skia`.
const MAX_STROKE_WIDTH: f64 = 4096.0;
/// Maximum estimated dash cycles per stroked shape (prevents CPU hang on huge dashed lines).
const MAX_DASH_CYCLES: f64 = 65_536.0;

#[must_use]
const fn valid_coord(v: f64) -> bool {
    v.is_finite() && v.abs() <= MAX_COORD
}

/// Tracks the per-draw blended pixel-write cap and enforces graceful abort on overflow.
pub struct WriteBudget {
    remaining: u64,
    max_writes: u64,
}

impl WriteBudget {
    #[must_use]
    pub fn new(viewport_pixels: u64) -> Self {
        let cap = viewport_pixels.saturating_mul(64).max(67_108_864);
        Self {
            remaining: cap,
            max_writes: cap,
        }
    }

    pub fn charge(&mut self, pixels: u64) -> Result<(), Error> {
        if pixels > self.remaining {
            self.remaining = 0;
            return Err(Error::WorkCapExceeded(format!(
                "raster pixel write budget ({}) exceeded",
                self.max_writes
            )));
        }
        self.remaining -= pixels;
        Ok(())
    }
}

/// Paints a slice of [`ResolvedShape`]s into `target` scaled by `scale`.
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "dispatches all 9 resolved shape variants plus translucent layers"
)]
pub fn paint_shapes(
    target: &mut Pixmap,
    shapes: &[ResolvedShape],
    scale: f32,
    text_cache: &mut TextCache,
    budget: &mut WriteBudget,
    scratch: &mut Option<Pixmap>,
    layer_depth: usize,
    inherited_opacity: f64,
) -> Result<(), Error> {
    let vp_w = target.width();
    let vp_h = target.height();
    let tx = Transform::from_scale(scale, scale);

    for shape in shapes {
        if !shape.opacity.is_finite() || shape.opacity <= 0.0 {
            continue;
        }
        let opacity = (shape.opacity * inherited_opacity).clamp(0.0, 1.0);
        if opacity <= 0.0 {
            continue;
        }
        match &shape.body {
            ResolvedBody::Layer {
                opacity: layer_opacity,
                shapes: children,
            } => {
                if !layer_opacity.is_finite() || *layer_opacity <= 0.0 || children.is_empty() {
                    continue;
                }
                let alpha = (layer_opacity * inherited_opacity).clamp(0.0, 1.0);
                if alpha <= 0.0 {
                    continue;
                }
                // Enforce the strict 2-buffer session cap (main + 1 reusable scratch buffer):
                // top-level translucent layers composite via the scratch Pixmap; deeper nested
                // layers fold their opacity into child shapes instead of allocating a 3rd buffer.
                if layer_depth > 0 {
                    paint_shapes(
                        target,
                        children,
                        scale,
                        text_cache,
                        budget,
                        scratch,
                        layer_depth + 1,
                        alpha,
                    )?;
                    continue;
                }
                let mut owned_layer = match scratch.take() {
                    Some(mut pm) if pm.width() == vp_w && pm.height() == vp_h => {
                        pm.data_mut().fill(0);
                        pm
                    }
                    _ => Pixmap::new(vp_w, vp_h).ok_or_else(|| {
                        Error::WorkCapExceeded("failed to allocate layer buffer".to_owned())
                    })?,
                };

                let res = paint_shapes(
                    &mut owned_layer,
                    children,
                    scale,
                    text_cache,
                    budget,
                    scratch,
                    1,
                    1.0,
                );
                if res.is_ok() {
                    budget.charge(u64::from(vp_w).saturating_mul(u64::from(vp_h)))?;
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "alpha is clamped to [0, 1]"
                    )]
                    let paint = PixmapPaint {
                        opacity: alpha as f32,
                        blend_mode: BlendMode::SourceOver,
                        quality: FilterQuality::Nearest,
                    };
                    target.draw_pixmap(
                        0,
                        0,
                        owned_layer.as_ref(),
                        &paint,
                        Transform::identity(),
                        None,
                    );
                }
                *scratch = Some(owned_layer);
                res?;
            }
            ResolvedBody::Rect {
                x,
                y,
                width,
                height,
                radius,
            } => {
                paint_rect(
                    target, *x, *y, *width, *height, *radius, shape, opacity, scale, tx, budget,
                )?;
            }
            ResolvedBody::Circle { x, y, r } => {
                paint_circle(target, *x, *y, *r, shape, opacity, scale, tx, budget)?;
            }
            ResolvedBody::Line { x1, y1, x2, y2 } => {
                paint_line(
                    target, *x1, *y1, *x2, *y2, shape, opacity, scale, tx, budget,
                )?;
            }
            ResolvedBody::Polyline { points } => {
                paint_poly(target, points, false, shape, opacity, scale, tx, budget)?;
            }
            ResolvedBody::Polygon { points } => {
                paint_poly(target, points, true, shape, opacity, scale, tx, budget)?;
            }
            ResolvedBody::Path { commands, .. } => {
                paint_svg_path(target, commands, shape, opacity, scale, tx, budget)?;
            }
            ResolvedBody::Text {
                x,
                y,
                text,
                size,
                weight,
                mono,
                anchor,
                middle_baseline,
            } => {
                if !valid_coord(*x) || !valid_coord(*y) || !size.is_finite() || *size <= 0.0 {
                    continue;
                }
                let fill_rgba = color_to_rgba8(shape.fill, opacity);
                let stroke_rgba = shape.stroke.and_then(|c| {
                    let rgba = color_to_rgba8(c, opacity)?;
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "clamped stroke width fits in f32"
                    )]
                    let sw = (shape.stroke_width.clamp(0.0, MAX_STROKE_WIDTH) as f32) * scale;
                    (sw.is_finite() && sw > 0.0).then_some((rgba, sw))
                });
                #[expect(clippy::cast_possible_truncation, reason = "screen coords fit in f32")]
                text_cache.draw_text(
                    target,
                    (*x as f32) * scale,
                    (*y as f32) * scale,
                    text,
                    (*size as f32) * scale,
                    *weight,
                    *mono,
                    *anchor,
                    *middle_baseline,
                    fill_rgba,
                    stroke_rgba,
                    budget,
                )?;
            }
            ResolvedBody::Image {
                x,
                y,
                width,
                height,
                columns,
                rows,
                smooth,
                pixels,
            } => {
                paint_image(
                    target, *x, *y, *width, *height, *columns, *rows, *smooth, pixels, opacity,
                    scale, budget,
                )?;
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "rect geometry + style + transform + budget"
)]
fn paint_rect(
    target: &mut Pixmap,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radius: Option<f64>,
    shape: &ResolvedShape,
    opacity: f64,
    scale: f32,
    tx: Transform,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if !valid_coord(x) || !valid_coord(y) || !valid_coord(width) || !valid_coord(height) {
        return Ok(());
    }
    if width <= 0.0 || height <= 0.0 {
        return Ok(());
    }
    let fill_rgba = color_to_rgba8(shape.fill, opacity);
    let stroke_rgba = shape.stroke.and_then(|c| color_to_rgba8(c, opacity));
    if fill_rgba.is_none() && stroke_rgba.is_none() {
        return Ok(());
    }

    let r = radius.unwrap_or(0.0);
    let has_radius = r.is_finite() && r > 0.0;

    let area = clipped_area(
        x,
        y,
        x + width,
        y + height,
        scale,
        target.width(),
        target.height(),
        if stroke_rgba.is_some() {
            shape.stroke_width
        } else {
            0.0
        },
    );
    if area == 0 {
        return Ok(());
    }

    if !has_radius && stroke_rgba.is_none() {
        // Fast path: axis-aligned filled rectangle via Pixmap::fill_rect.
        let Some([cr, cg, cb, ca]) = fill_rgba else {
            return Ok(());
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "bounded rect coords fit in f32"
        )]
        let Some(rect) = Rect::from_xywh(
            (x as f32) * scale,
            (y as f32) * scale,
            (width as f32) * scale,
            (height as f32) * scale,
        ) else {
            return Ok(());
        };
        budget.charge(area)?;
        let mut paint = Paint::default();
        paint.set_color_rgba8(cr, cg, cb, ca);
        paint.anti_alias = true;
        target.fill_rect(rect, &paint, Transform::identity(), None);
        return Ok(());
    }

    let Some(path) = build_rect_path(x, y, width, height, if has_radius { r } else { 0.0 }) else {
        return Ok(());
    };
    paint_path_with_style(
        target,
        &path,
        fill_rgba,
        stroke_rgba,
        shape,
        tx,
        area,
        budget,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "circle geometry + style + transform + budget"
)]
fn paint_circle(
    target: &mut Pixmap,
    x: f64,
    y: f64,
    r: f64,
    shape: &ResolvedShape,
    opacity: f64,
    scale: f32,
    tx: Transform,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if !valid_coord(x) || !valid_coord(y) || !valid_coord(r) || r <= 0.0 {
        return Ok(());
    }
    let fill_rgba = color_to_rgba8(shape.fill, opacity);
    let stroke_rgba = shape.stroke.and_then(|c| color_to_rgba8(c, opacity));
    if fill_rgba.is_none() && stroke_rgba.is_none() {
        return Ok(());
    }
    let area = clipped_area(
        x - r,
        y - r,
        x + r,
        y + r,
        scale,
        target.width(),
        target.height(),
        if stroke_rgba.is_some() {
            shape.stroke_width
        } else {
            0.0
        },
    );
    if area == 0 {
        return Ok(());
    }
    #[expect(clippy::cast_possible_truncation, reason = "circle params fit in f32")]
    let Some(path) = PathBuilder::from_circle(x as f32, y as f32, r as f32) else {
        return Ok(());
    };
    paint_path_with_style(
        target,
        &path,
        fill_rgba,
        stroke_rgba,
        shape,
        tx,
        area,
        budget,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "line geometry + style + transform + budget"
)]
fn paint_line(
    target: &mut Pixmap,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    shape: &ResolvedShape,
    opacity: f64,
    scale: f32,
    tx: Transform,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if !valid_coord(x1) || !valid_coord(y1) || !valid_coord(x2) || !valid_coord(y2) {
        return Ok(());
    }
    let Some(stroke_rgba) = shape.stroke.and_then(|c| color_to_rgba8(c, opacity)) else {
        return Ok(());
    };
    let area = clipped_area(
        x1.min(x2),
        y1.min(y2),
        x1.max(x2),
        y1.max(y2),
        scale,
        target.width(),
        target.height(),
        shape.stroke_width,
    );
    if area == 0 {
        return Ok(());
    }
    let mut pb = PathBuilder::new();
    #[expect(clippy::cast_possible_truncation, reason = "line endpoints fit in f32")]
    {
        pb.move_to(x1 as f32, y1 as f32);
        pb.line_to(x2 as f32, y2 as f32);
    }
    let Some(path) = pb.finish() else {
        return Ok(());
    };
    paint_path_with_style(
        target,
        &path,
        None,
        Some(stroke_rgba),
        shape,
        tx,
        area,
        budget,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "polyline/polygon geometry + style + transform + budget"
)]
fn paint_poly(
    target: &mut Pixmap,
    points: &[f64],
    closed: bool,
    shape: &ResolvedShape,
    opacity: f64,
    scale: f32,
    tx: Transform,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if points.len() < 4 {
        return Ok(());
    }
    let fill_rgba = if closed {
        color_to_rgba8(shape.fill, opacity)
    } else {
        None
    };
    let stroke_rgba = shape.stroke.and_then(|c| color_to_rgba8(c, opacity));
    if fill_rgba.is_none() && stroke_rgba.is_none() {
        return Ok(());
    }
    let mut pb = PathBuilder::new();
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut first = true;
    for &[x, y] in points.as_chunks::<2>().0 {
        if !valid_coord(x) || !valid_coord(y) {
            return Ok(());
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
        #[expect(clippy::cast_possible_truncation, reason = "point coords fit in f32")]
        if first {
            pb.move_to(x as f32, y as f32);
            first = false;
        } else {
            pb.line_to(x as f32, y as f32);
        }
    }
    if closed {
        pb.close();
    }
    let area = clipped_area(
        min_x,
        min_y,
        max_x,
        max_y,
        scale,
        target.width(),
        target.height(),
        if stroke_rgba.is_some() {
            shape.stroke_width
        } else {
            0.0
        },
    );
    if area == 0 {
        return Ok(());
    }
    let Some(path) = pb.finish() else {
        return Ok(());
    };
    paint_path_with_style(
        target,
        &path,
        fill_rgba,
        stroke_rgba,
        shape,
        tx,
        area,
        budget,
    )
}

fn paint_svg_path(
    target: &mut Pixmap,
    commands: &[PathCmd],
    shape: &ResolvedShape,
    opacity: f64,
    scale: f32,
    tx: Transform,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if commands.is_empty() {
        return Ok(());
    }
    let fill_rgba = color_to_rgba8(shape.fill, opacity);
    let stroke_rgba = shape.stroke.and_then(|c| color_to_rgba8(c, opacity));
    if fill_rgba.is_none() && stroke_rgba.is_none() {
        return Ok(());
    }
    let mut pb = PathBuilder::new();
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut track = |x: f64, y: f64| -> bool {
        if !valid_coord(x) || !valid_coord(y) {
            return false;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
        true
    };
    for &cmd in commands {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "validated path coords fit in f32"
        )]
        match cmd {
            PathCmd::MoveTo(x, y) => {
                if !track(x, y) {
                    return Ok(());
                }
                pb.move_to(x as f32, y as f32);
            }
            PathCmd::LineTo(x, y) => {
                if !track(x, y) {
                    return Ok(());
                }
                pb.line_to(x as f32, y as f32);
            }
            PathCmd::QuadTo(x1, y1, x, y) => {
                if !track(x1, y1) || !track(x, y) {
                    return Ok(());
                }
                pb.quad_to(x1 as f32, y1 as f32, x as f32, y as f32);
            }
            PathCmd::CubicTo(x1, y1, x2, y2, x, y) => {
                if !track(x1, y1) || !track(x2, y2) || !track(x, y) {
                    return Ok(());
                }
                pb.cubic_to(
                    x1 as f32, y1 as f32, x2 as f32, y2 as f32, x as f32, y as f32,
                );
            }
            PathCmd::Close => pb.close(),
        }
    }
    if !min_x.is_finite() {
        return Ok(());
    }
    let area = clipped_area(
        min_x,
        min_y,
        max_x,
        max_y,
        scale,
        target.width(),
        target.height(),
        if stroke_rgba.is_some() {
            shape.stroke_width
        } else {
            0.0
        },
    );
    if area == 0 {
        return Ok(());
    }
    let Some(path) = pb.finish() else {
        return Ok(());
    };
    paint_path_with_style(
        target,
        &path,
        fill_rgba,
        stroke_rgba,
        shape,
        tx,
        area,
        budget,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "image geometry + pixels + transform + budget"
)]
fn paint_image(
    target: &mut Pixmap,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    columns: u32,
    rows: u32,
    smooth: bool,
    pixels: &[u8],
    opacity: f64,
    scale: f32,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if !valid_coord(x) || !valid_coord(y) || !valid_coord(width) || !valid_coord(height) {
        return Ok(());
    }
    if width <= 0.0 || height <= 0.0 || columns == 0 || rows == 0 {
        return Ok(());
    }
    let expected = (columns as usize)
        .checked_mul(rows as usize)
        .and_then(|n| n.checked_mul(4));
    if expected != Some(pixels.len()) {
        return Ok(());
    }
    let area = clipped_area(
        x,
        y,
        x + width,
        y + height,
        scale,
        target.width(),
        target.height(),
        0.0,
    );
    if area == 0 {
        return Ok(());
    }
    budget.charge(area)?;

    // tiny-skia expects premultiplied RGBA8 input in Pixmap.
    let Some(mut src) = Pixmap::new(columns, rows) else {
        return Ok(());
    };
    let dst = src.data_mut();
    for (s, d) in pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        let a = u32::from(s[3]);
        if a == 255 {
            d.copy_from_slice(s);
        } else if a == 0 {
            d.copy_from_slice(&[0, 0, 0, 0]);
        } else {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "premultiplied channel <= 255"
            )]
            {
                d[0] = ((u32::from(s[0]) * a + 127) / 255) as u8;
                d[1] = ((u32::from(s[1]) * a + 127) / 255) as u8;
                d[2] = ((u32::from(s[2]) * a + 127) / 255) as u8;
                d[3] = s[3];
            }
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "image scale fits in f32"
    )]
    let sx = (width as f32) * scale / (columns as f32);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "image scale fits in f32"
    )]
    let sy = (height as f32) * scale / (rows as f32);
    #[expect(clippy::cast_possible_truncation, reason = "image origin fits in f32")]
    let tx = Transform::from_row(sx, 0.0, 0.0, sy, (x as f32) * scale, (y as f32) * scale);
    #[expect(clippy::cast_possible_truncation, reason = "opacity clamped to [0, 1]")]
    let paint = PixmapPaint {
        opacity: opacity as f32,
        blend_mode: BlendMode::SourceOver,
        quality: if smooth {
            FilterQuality::Bilinear
        } else {
            FilterQuality::Nearest
        },
    };
    target.draw_pixmap(0, 0, src.as_ref(), &paint, tx, None);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "fills and/or strokes one Path with budget accounting"
)]
fn paint_path_with_style(
    target: &mut Pixmap,
    path: &Path,
    fill_rgba: Option<[u8; 4]>,
    stroke_rgba: Option<[u8; 4]>,
    shape: &ResolvedShape,
    tx: Transform,
    area: u64,
    budget: &mut WriteBudget,
) -> Result<(), Error> {
    if let Some([r, g, b, a]) = fill_rgba {
        budget.charge(area)?;
        let mut paint = Paint::default();
        paint.set_color_rgba8(r, g, b, a);
        paint.anti_alias = true;
        target.fill_path(path, &paint, FillRule::Winding, tx, None);
    }
    if let Some([r, g, b, a]) = stroke_rgba
        && shape.stroke_width.is_finite()
        && shape.stroke_width > 0.0
    {
        budget.charge(area)?;
        let mut paint = Paint::default();
        paint.set_color_rgba8(r, g, b, a);
        paint.anti_alias = true;
        let pb_bounds = path.bounds();
        let approx_perim =
            2.0 * (f64::from(pb_bounds.width().abs()) + f64::from(pb_bounds.height().abs()));
        let dash = build_stroke_dash(&shape.dash, approx_perim);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "clamped stroke width fits in f32"
        )]
        let stroke = Stroke {
            width: shape.stroke_width.min(MAX_STROKE_WIDTH) as f32,
            miter_limit: 4.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            dash,
        };
        target.stroke_path(path, &paint, &stroke, tx, None);
    }
    Ok(())
}

fn build_rect_path(left: f64, top: f64, width: f64, height: f64, radius: f64) -> Option<Path> {
    #[expect(clippy::cast_possible_truncation, reason = "rect coords fit in f32")]
    let (x0, y0, wf, hf) = (left as f32, top as f32, width as f32, height as f32);
    if !x0.is_finite() || !y0.is_finite() || !wf.is_finite() || !hf.is_finite() {
        return None;
    }
    if radius <= 0.0 {
        return Rect::from_xywh(x0, y0, wf, hf).map(PathBuilder::from_rect);
    }
    #[expect(clippy::cast_possible_truncation, reason = "radius fits in f32")]
    let rad = (radius as f32).min(wf * 0.5).min(hf * 0.5);
    let ctrl = rad * KAPPA;
    let x1 = x0 + wf;
    let y1 = y0 + hf;
    let mut pb = PathBuilder::new();
    pb.move_to(x0 + rad, y0);
    pb.line_to(x1 - rad, y0);
    pb.cubic_to(x1 - rad + ctrl, y0, x1, y0 + rad - ctrl, x1, y0 + rad);
    pb.line_to(x1, y1 - rad);
    pb.cubic_to(x1, y1 - rad + ctrl, x1 - rad + ctrl, y1, x1 - rad, y1);
    pb.line_to(x0 + rad, y1);
    pb.cubic_to(x0 + rad - ctrl, y1, x0, y1 - rad + ctrl, x0, y1 - rad);
    pb.line_to(x0, y0 + rad);
    pb.cubic_to(x0, y0 + rad - ctrl, x0 + rad - ctrl, y0, x0 + rad, y0);
    pb.close();
    pb.finish()
}

fn build_stroke_dash(dash: &[f64], approx_perim: f64) -> Option<StrokeDash> {
    if dash.is_empty() {
        return None;
    }
    let mut vals: Vec<f32> = Vec::with_capacity(dash.len() * 2);
    let mut period = 0.0_f64;
    for &d in dash {
        if !d.is_finite() || d < 0.0 || d > MAX_COORD {
            return None;
        }
        period += d;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "bounded dash length fits in f32"
        )]
        vals.push(d as f32);
    }
    if vals.len() % 2 == 1 {
        let len = vals.len();
        vals.extend_from_within(..len);
        period *= 2.0;
    }
    if period <= 0.01 || !approx_perim.is_finite() || (approx_perim / period) > MAX_DASH_CYCLES {
        return None;
    }
    StrokeDash::new(vals, 0.0)
}

#[must_use]
fn color_to_rgba8(color: Color, opacity: f64) -> Option<[u8; 4]> {
    match color {
        Color::None | Color::Transparent => None,
        Color::Rgb(r, g, b) => {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "opacity clamped to [0, 1] -> [0, 255]"
            )]
            let a = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            (a > 0).then_some([r, g, b, a])
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "clamped viewport-clipped bounding box area for pixel write budget"
)]
fn clipped_area(
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    scale: f32,
    vp_w: u32,
    vp_h: u32,
    stroke_pad: f64,
) -> u64 {
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return 0;
    }
    let s = f64::from(scale);
    let pad = if stroke_pad.is_finite() && stroke_pad > 0.0 {
        (stroke_pad * 0.5).mul_add(s, 2.0)
    } else {
        1.0
    };
    let x0 = min_x.mul_add(s, -pad).floor().clamp(0.0, f64::from(vp_w));
    let y0 = min_y.mul_add(s, -pad).floor().clamp(0.0, f64::from(vp_h));
    let x1 = max_x.mul_add(s, pad).ceil().clamp(0.0, f64::from(vp_w));
    let y1 = max_y.mul_add(s, pad).ceil().clamp(0.0, f64::from(vp_h));
    if x1 <= x0 || y1 <= y0 {
        return 0;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to viewport dimensions"
    )]
    let w = (x1 - x0) as u64;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to viewport dimensions"
    )]
    let h = (y1 - y0) as u64;
    w.saturating_mul(h)
}
