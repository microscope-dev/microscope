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
                    target,
                    *x,
                    *y,
                    *width,
                    *height,
                    *radius,
                    shape,
                    opacity,
                    scale,
                    tx,
                    layer_depth == 0,
                    budget,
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
                    target,
                    *x,
                    *y,
                    *width,
                    *height,
                    *columns,
                    *rows,
                    *smooth,
                    pixels,
                    opacity,
                    scale,
                    layer_depth == 0,
                    budget,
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
    dst_opaque: bool,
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
        // Fast path: axis-aligned filled rectangle.
        let Some([cr, cg, cb, ca]) = fill_rgba else {
            return Ok(());
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "bounded rect coords fit in f32"
        )]
        let (rx, ry, rw, rh) = (
            (x as f32) * scale,
            (y as f32) * scale,
            (width as f32) * scale,
            (height as f32) * scale,
        );
        if try_fill_aligned_rect(
            target,
            rx,
            ry,
            rw,
            rh,
            [cr, cg, cb, ca],
            dst_opaque,
            area,
            budget,
        )? {
            return Ok(());
        }
        let Some(rect) = Rect::from_xywh(rx, ry, rw, rh) else {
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
    dst_opaque: bool,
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

    // Fast direct nearest-neighbor integer-scale blit (covers 1x and 2x Retina dense
    // flamegraphs with zero temporary Pixmap allocation and skips alpha == 0 pixels).
    if !smooth
        && try_blit_nearest_integer_image(
            target, x, y, width, height, columns, rows, pixels, opacity, scale, dst_opaque,
        )
    {
        return Ok(());
    }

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

/// Exact bit-identical division `(x + 127) / 255` for all `x` in `0..=65025`
/// (`255 * 255`) using wrapping shift-add so `overflow-checks = true` never
/// inserts panic branches or blocks LLVM NEON/AVX2 auto-vectorization.
#[inline]
const fn div255(x: u16) -> u8 {
    let t = x.wrapping_add(128);
    (t.wrapping_add(t >> 8) >> 8) as u8
}

#[inline]
fn blend_span_translucent(
    dst_span: &mut [u8],
    sr: u16,
    sg: u16,
    sb: u16,
    eff_a: u16,
    inv_a: u16,
    dst_opaque: bool,
) {
    if dst_opaque {
        // Uniform 16-byte loop (writing all 4 channels including alpha = 255 since
        // `eff_a * 255 + 255 * (255 - eff_a) == 65025 -> div255(65025) == 255`)
        // so LLVM emits full 128-bit NEON / AVX2 SIMD vector instructions.
        let sa_full = eff_a.wrapping_mul(255);
        let src_vec: [u16; 16] = [
            sr, sg, sb, sa_full, sr, sg, sb, sa_full, sr, sg, sb, sa_full, sr, sg, sb, sa_full,
        ];
        let (chunks, rem) = dst_span.as_chunks_mut::<16>();
        for c in chunks {
            for i in 0..16 {
                c[i] = div255(src_vec[i].wrapping_add(u16::from(c[i]).wrapping_mul(inv_a)));
            }
        }
        for d in rem.as_chunks_mut::<4>().0 {
            d[0] = div255(sr.wrapping_add(u16::from(d[0]).wrapping_mul(inv_a)));
            d[1] = div255(sg.wrapping_add(u16::from(d[1]).wrapping_mul(inv_a)));
            d[2] = div255(sb.wrapping_add(u16::from(d[2]).wrapping_mul(inv_a)));
        }
        return;
    }

    for d in dst_span.as_chunks_mut::<4>().0 {
        d[0] = div255(sr.wrapping_add(u16::from(d[0]).wrapping_mul(inv_a)));
        d[1] = div255(sg.wrapping_add(u16::from(d[1]).wrapping_mul(inv_a)));
        d[2] = div255(sb.wrapping_add(u16::from(d[2]).wrapping_mul(inv_a)));
        d[3] = eff_a
            .wrapping_add(u16::from(div255(u16::from(d[3]).wrapping_mul(inv_a))))
            .min(255) as u8;
    }
}

#[inline]
fn is_near_int(v: f32) -> bool {
    (v - v.round()).abs() <= 1e-3
}

/// Fast direct scanline fill for pixel-aligned axis-aligned rectangles, bypassing
/// `tiny_skia::fill_rect` pipeline setup and per-tile `u16x16` blending overhead.
#[expect(
    clippy::too_many_arguments,
    reason = "pixel-aligned rectangle geometry, color, and write budget"
)]
fn try_fill_aligned_rect(
    target: &mut Pixmap,
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
    [cr, cg, cb, ca]: [u8; 4],
    dst_opaque: bool,
    area: u64,
    budget: &mut WriteBudget,
) -> Result<bool, Error> {
    if !is_near_int(rx) || !is_near_int(ry) || !is_near_int(rx + rw) || !is_near_int(ry + rh) {
        return Ok(false);
    }
    let Ok(tw) = i32::try_from(target.width()) else {
        return Ok(false);
    };
    let Ok(th) = i32::try_from(target.height()) else {
        return Ok(false);
    };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated finite coordinates within MAX_COORD"
    )]
    let x0 = (rx.round() as i32).clamp(0, tw);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated finite coordinates within MAX_COORD"
    )]
    let y0 = (ry.round() as i32).clamp(0, th);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated finite coordinates within MAX_COORD"
    )]
    let x1 = ((rx + rw).round() as i32).clamp(0, tw);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated finite coordinates within MAX_COORD"
    )]
    let y1 = ((ry + rh).round() as i32).clamp(0, th);
    if x1 <= x0 || y1 <= y0 {
        return Ok(true);
    }

    budget.charge(area)?;
    let ux0 = usize::try_from(x0).unwrap_or(0);
    let ux1 = usize::try_from(x1).unwrap_or(0);
    let uy0 = usize::try_from(y0).unwrap_or(0);
    let uy1 = usize::try_from(y1).unwrap_or(0);
    let stride = (target.width() as usize) * 4;
    let data = target.data_mut();

    if ca == 255 {
        let px = [cr, cg, cb, 255];
        for row in uy0..uy1 {
            let start = row * stride + ux0 * 4;
            let end = row * stride + ux1 * 4;
            data[start..end].as_chunks_mut::<4>().0.fill(px);
        }
    } else {
        let a = u16::from(ca);
        let inv_a = 255 - a;
        let sr = u16::from(cr) * a;
        let sg = u16::from(cg) * a;
        let sb = u16::from(cb) * a;
        for row in uy0..uy1 {
            let start = row * stride + ux0 * 4;
            let end = row * stride + ux1 * 4;
            blend_span_translucent(&mut data[start..end], sr, sg, sb, a, inv_a, dst_opaque);
        }
    }
    Ok(true)
}

/// Fast zero-allocation direct nearest-neighbor composite for integer-aligned
/// integer-scaled RGBA8 images (e.g. 1x and 2x Retina dense flamegraph bitmaps),
/// skipping `alpha == 0` pixels and avoiding a temporary premultiplied `Pixmap`.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "image geometry, pixel buffer, opacity, and target scale"
)]
fn try_blit_nearest_integer_image(
    target: &mut Pixmap,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    columns: u32,
    rows: u32,
    pixels: &[u8],
    opacity: f64,
    scale: f32,
    dst_opaque: bool,
) -> bool {
    let s = f64::from(scale);
    let h_scale_f = (width * s) / f64::from(columns);
    let v_scale_f = (height * s) / f64::from(rows);
    let h_scale_r = h_scale_f.round();
    let v_scale_r = v_scale_f.round();
    if (h_scale_f - h_scale_r).abs() > 1e-3
        || (v_scale_f - v_scale_r).abs() > 1e-3
        || !(1.0..=4.0).contains(&h_scale_r)
        || !(1.0..=4.0).contains(&v_scale_r)
    {
        return false;
    }
    let left_f = x * s;
    let top_f = y * s;
    if (left_f - left_f.round()).abs() > 1e-3 || (top_f - top_f.round()).abs() > 1e-3 {
        return false;
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated in 1..=4"
    )]
    let h_scale = h_scale_r as u32;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated in 1..=4"
    )]
    let v_scale = v_scale_r as u32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated bounded screen coordinates"
    )]
    let base_left = left_f.round() as i64;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated bounded screen coordinates"
    )]
    let base_top = top_f.round() as i64;

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "opacity clamped to [0, 1]"
    )]
    let op_u16 = (opacity.clamp(0.0, 1.0) * 255.0).round() as u16;
    if op_u16 == 0 {
        return true;
    }

    let canvas_width = i64::from(target.width());
    let canvas_height = i64::from(target.height());
    let h_scale_i64 = i64::from(h_scale);
    let v_scale_i64 = i64::from(v_scale);
    let cols = columns as usize;
    let dst_stride = (target.width() as usize) * 4;
    let dst = target.data_mut();

    for src_y in 0..rows {
        let row_top = base_top + i64::from(src_y) * v_scale_i64;
        if row_top >= canvas_height {
            break;
        }
        let row_bot = row_top + v_scale_i64;
        if row_bot <= 0 {
            continue;
        }
        let dst_row_begin = usize::try_from(row_top.max(0)).unwrap_or(0);
        let dst_row_end = usize::try_from(row_bot.min(canvas_height)).unwrap_or(0);
        let src_row_idx = src_y as usize;
        let src_row = &pixels[src_row_idx * cols * 4..(src_row_idx + 1) * cols * 4];
        let (src_pxs, _) = src_row.as_chunks::<4>();

        let col_start = if base_left < 0 {
            usize::try_from((-base_left) / h_scale_i64).unwrap_or(0)
        } else {
            0
        };
        if col_start >= cols {
            continue;
        }

        // Coalesce contiguous runs of identical source pixels (typical in
        // flamegraph/heatmap bitmaps) so alpha skips and blend setup happen once per run.
        let mut src_x = col_start;
        while src_x < cols {
            let s_px = src_pxs[src_x];
            let sa = u16::from(s_px[3]);
            if sa == 0 {
                src_x += 1;
                while src_x < cols && src_pxs[src_x][3] == 0 {
                    src_x += 1;
                }
                continue;
            }
            let run_start = src_x;
            src_x += 1;
            while src_x < cols && src_pxs[src_x] == s_px {
                src_x += 1;
            }
            let col_left = base_left + i64::try_from(run_start).unwrap_or(i64::MAX) * h_scale_i64;
            if col_left >= canvas_width {
                break;
            }
            let col_right = base_left + i64::try_from(src_x).unwrap_or(i64::MAX) * h_scale_i64;
            if col_right <= 0 {
                continue;
            }
            let dst_col_begin = usize::try_from(col_left.max(0)).unwrap_or(0);
            let dst_col_end = usize::try_from(col_right.min(canvas_width)).unwrap_or(0);
            let eff_a = if op_u16 == 255 {
                sa
            } else {
                u16::from(div255(sa * op_u16))
            };
            if eff_a == 0 {
                continue;
            }

            if eff_a == 255 {
                let px = [s_px[0], s_px[1], s_px[2], 255];
                for dy in dst_row_begin..dst_row_end {
                    let row_off = dy * dst_stride;
                    dst[row_off + dst_col_begin * 4..row_off + dst_col_end * 4]
                        .as_chunks_mut::<4>()
                        .0
                        .fill(px);
                }
            } else {
                let inv_a = 255 - eff_a;
                let sr = u16::from(s_px[0]) * eff_a;
                let sg = u16::from(s_px[1]) * eff_a;
                let sb = u16::from(s_px[2]) * eff_a;
                for dy in dst_row_begin..dst_row_end {
                    let row_off = dy * dst_stride;
                    blend_span_translucent(
                        &mut dst[row_off + dst_col_begin * 4..row_off + dst_col_end * 4],
                        sr,
                        sg,
                        sb,
                        eff_a,
                        inv_a,
                        dst_opaque,
                    );
                }
            }
        }
    }
    true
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

#[cfg(test)]
mod tests {
    use super::div255;

    #[test]
    fn div255_is_bit_exact_for_all_u8_product_sums() {
        for x in 0..=65_025_u16 {
            let expected = u8::try_from((u32::from(x) + 127) / 255).expect("<= 255");
            assert_eq!(div255(x), expected, "mismatch at x={x}");
        }
    }
}
