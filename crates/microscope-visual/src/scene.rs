//! Normalized display list (`ResolvedScene`) consumed identically by the SVG
//! renderer, CPU rasterizer, and hit-tester.
//!
//! Resolves `Group (x, y)` translations, canonical `Palette` style defaults,
//! multiplicative opacity, and segment-capped SVG path subdivision once so
//! every backend agrees on geometry and style.

use std::f64::consts::{FRAC_PI_2, PI, TAU};

use crate::{Anchor, Band, Color, Drawing, Error, Palette, Shape, ShapeBody, TimeAxis};

/// Hard cap on flattened path segments per drawing across all `Path` shapes.
pub const MAX_PATH_SEGMENTS: usize = 262_144;

/// A single geometric command inside a resolved SVG `Path`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathCmd {
    MoveTo(f64, f64),
    LineTo(f64, f64),
    QuadTo(f64, f64, f64, f64),
    CubicTo(f64, f64, f64, f64, f64, f64),
    Close,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ResolvedBody {
    Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        radius: Option<f64>,
    },
    Circle {
        x: f64,
        y: f64,
        r: f64,
    },
    Line {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    Polyline {
        points: Vec<f64>,
    },
    Polygon {
        points: Vec<f64>,
    },
    Path {
        d: String,
        commands: Vec<PathCmd>,
    },
    Text {
        x: f64,
        y: f64,
        text: String,
        size: f64,
        weight: u16,
        mono: bool,
        anchor: Anchor,
        middle_baseline: bool,
    },
    Image {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        columns: u32,
        rows: u32,
        smooth: bool,
        pixels: Vec<u8>,
    },
    /// Translucent group subtree requiring offscreen compositing before blending.
    Layer {
        opacity: f64,
        shapes: Vec<ResolvedShape>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedShape {
    pub body: ResolvedBody,
    pub fill: Color,
    pub stroke: Option<Color>,
    pub stroke_width: f64,
    pub opacity: f64,
    pub dash: Vec<f64>,
    pub title: Option<String>,
    pub select: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedScene {
    pub width: f64,
    pub height: f64,
    pub background: Color,
    pub caption: Option<String>,
    pub time_axis: Option<TimeAxis>,
    pub bands: Option<Vec<Band>>,
    pub shapes: Vec<ResolvedShape>,
}

#[derive(Clone)]
struct Inherited {
    dx: f64,
    dy: f64,
    fill: Color,
    stroke: Option<Color>,
    stroke_width: f64,
    dash: Vec<f64>,
    opacity: f64,
    title: Option<String>,
    select: Option<String>,
}

/// Normalizes a decoded [`Drawing`] against `palette` into a flat [`ResolvedScene`].
pub fn resolve_scene(drawing: &Drawing, palette: &Palette) -> Result<ResolvedScene, Error> {
    let ink = palette.ink_color();
    let root = Inherited {
        dx: 0.0,
        dy: 0.0,
        fill: ink,
        stroke: None,
        stroke_width: 1.0,
        dash: Vec::new(),
        opacity: 1.0,
        title: None,
        select: None,
    };
    let mut shapes = Vec::with_capacity(drawing.shapes.len());
    let mut segment_budget = MAX_PATH_SEGMENTS;
    for shape in &drawing.shapes {
        resolve_shape(shape, &root, ink, &mut shapes, &mut segment_budget)?;
    }
    Ok(ResolvedScene {
        width: drawing.width,
        height: drawing.height,
        background: palette.surface_color(),
        caption: drawing.caption.clone(),
        time_axis: drawing.time_axis,
        bands: drawing.bands.clone(),
        shapes,
    })
}

fn count_leaves(shapes: &[Shape]) -> usize {
    let mut count = 0;
    for s in shapes {
        match &s.body {
            ShapeBody::Group { shapes: inner, .. } => {
                count += count_leaves(inner);
            }
            _ => count += 1,
        }
        if count > 1 {
            return count;
        }
    }
    count
}

#[expect(
    clippy::too_many_lines,
    reason = "handles all 9 shape variants with group flattening and style inheritance"
)]
fn resolve_shape(
    shape: &Shape,
    parent: &Inherited,
    ink: Color,
    out: &mut Vec<ResolvedShape>,
    segment_budget: &mut usize,
) -> Result<(), Error> {
    let own_fill = shape.fill.unwrap_or(parent.fill);
    let own_stroke = shape.stroke.or(parent.stroke);
    let own_stroke_width = shape.stroke_width.unwrap_or(parent.stroke_width);
    let own_dash = if shape.dash.is_empty() {
        parent.dash.clone()
    } else {
        shape.dash.clone()
    };
    let own_title = shape.title.clone().or_else(|| parent.title.clone());
    let own_select = shape.select.clone().or_else(|| parent.select.clone());
    let shape_opacity = shape.opacity.unwrap_or(1.0);

    if let ShapeBody::Group { x, y, shapes } = &shape.body {
        let needs_layer = shape_opacity < 1.0 && count_leaves(shapes) > 1;
        let child_inherited = Inherited {
            dx: parent.dx + *x,
            dy: parent.dy + *y,
            fill: own_fill,
            stroke: own_stroke,
            stroke_width: own_stroke_width,
            dash: own_dash,
            opacity: if needs_layer {
                1.0
            } else {
                parent.opacity * shape_opacity
            },
            title: own_title,
            select: own_select,
        };
        if needs_layer {
            let mut layer_shapes = Vec::with_capacity(shapes.len());
            for child in shapes {
                resolve_shape(
                    child,
                    &child_inherited,
                    ink,
                    &mut layer_shapes,
                    segment_budget,
                )?;
            }
            out.push(ResolvedShape {
                body: ResolvedBody::Layer {
                    opacity: parent.opacity * shape_opacity,
                    shapes: layer_shapes,
                },
                fill: Color::None,
                stroke: None,
                stroke_width: 1.0,
                opacity: parent.opacity * shape_opacity,
                dash: Vec::new(),
                title: None,
                select: None,
            });
        } else {
            for child in shapes {
                resolve_shape(child, &child_inherited, ink, out, segment_budget)?;
            }
        }
        return Ok(());
    }

    let opacity = parent.opacity * shape_opacity;
    let dx = parent.dx;
    let dy = parent.dy;

    let (body, is_line_like) = match &shape.body {
        ShapeBody::Rect {
            x,
            y,
            width,
            height,
            radius,
        } => (
            ResolvedBody::Rect {
                x: x + dx,
                y: y + dy,
                width: *width,
                height: *height,
                radius: *radius,
            },
            false,
        ),
        ShapeBody::Circle { x, y, r } => (
            ResolvedBody::Circle {
                x: x + dx,
                y: y + dy,
                r: *r,
            },
            false,
        ),
        ShapeBody::Line { x1, y1, x2, y2 } => (
            ResolvedBody::Line {
                x1: x1 + dx,
                y1: y1 + dy,
                x2: x2 + dx,
                y2: y2 + dy,
            },
            true,
        ),
        ShapeBody::Polyline { points } => (
            ResolvedBody::Polyline {
                points: translate_points(points, dx, dy),
            },
            true,
        ),
        ShapeBody::Polygon { points } => (
            ResolvedBody::Polygon {
                points: translate_points(points, dx, dy),
            },
            false,
        ),
        ShapeBody::Path { d } => {
            let commands = parse_svg_path(d, dx, dy, segment_budget)?;
            (
                ResolvedBody::Path {
                    d: if dx == 0.0 && dy == 0.0 {
                        d.clone()
                    } else {
                        commands_to_svg_d(&commands)
                    },
                    commands,
                },
                false,
            )
        }
        ShapeBody::Text {
            x,
            y,
            text,
            size,
            weight,
            mono,
            anchor,
            middle_baseline,
        } => (
            ResolvedBody::Text {
                x: x + dx,
                y: y + dy,
                text: text.clone(),
                size: size.unwrap_or(12.0),
                weight: weight.unwrap_or(400),
                mono: *mono,
                anchor: *anchor,
                middle_baseline: *middle_baseline,
            },
            false,
        ),
        ShapeBody::Image {
            x,
            y,
            width,
            height,
            columns,
            rows,
            smooth,
            pixels,
        } => (
            ResolvedBody::Image {
                x: x + dx,
                y: y + dy,
                width: *width,
                height: *height,
                columns: *columns,
                rows: *rows,
                smooth: *smooth,
                pixels: pixels.clone(),
            },
            false,
        ),
        ShapeBody::Group { .. } => return Ok(()),
    };

    let (fill, stroke) = if is_line_like {
        (Color::None, Some(own_stroke.unwrap_or(ink)))
    } else {
        (own_fill, own_stroke)
    };

    out.push(ResolvedShape {
        body,
        fill,
        stroke,
        stroke_width: own_stroke_width,
        opacity,
        dash: own_dash,
        title: own_title,
        select: own_select,
    });
    Ok(())
}

fn translate_points(points: &[f64], dx: f64, dy: f64) -> Vec<f64> {
    let mut out = Vec::with_capacity(points.len());
    for &[px, py] in points.as_chunks::<2>().0 {
        out.push(px + dx);
        out.push(py + dy);
    }
    out
}

fn commands_to_svg_d(commands: &[PathCmd]) -> String {
    use std::fmt::Write as _;
    let mut d = String::with_capacity(commands.len() * 16);
    for cmd in commands {
        if !d.is_empty() {
            d.push(' ');
        }
        match *cmd {
            PathCmd::MoveTo(x, y) => {
                let _ = write!(d, "M{x} {y}");
            }
            PathCmd::LineTo(x, y) => {
                let _ = write!(d, "L{x} {y}");
            }
            PathCmd::QuadTo(cx, cy, x, y) => {
                let _ = write!(d, "Q{cx} {cy} {x} {y}");
            }
            PathCmd::CubicTo(c1x, c1y, c2x, c2y, x, y) => {
                let _ = write!(d, "C{c1x} {c1y} {c2x} {c2y} {x} {y}");
            }
            PathCmd::Close => d.push('Z'),
        }
    }
    d
}

/// Parses an SVG path `d` string into absolute [`PathCmd`] segments translated
/// by `(dx, dy)`, converting elliptical arcs (`A`/`a`) to cubic Bezier curves
/// and deducting emitted segments from `budget`.
#[expect(
    clippy::too_many_lines,
    reason = "SVG path grammar has 10 command families"
)]
pub fn parse_svg_path(
    d: &str,
    dx: f64,
    dy: f64,
    budget: &mut usize,
) -> Result<Vec<PathCmd>, Error> {
    let mut p = PathParser::new(d);
    let mut cmds = Vec::new();
    let mut cx = 0.0_f64;
    let mut cy = 0.0_f64;
    let mut sx = 0.0_f64;
    let mut sy = 0.0_f64;
    let mut last_cubic_ctrl: Option<(f64, f64)> = None;
    let mut last_quad_ctrl: Option<(f64, f64)> = None;
    let mut cmd = 0_u8;

    let push_cmd = |cmds: &mut Vec<PathCmd>, budget: &mut usize, c: PathCmd| -> Result<(), Error> {
        if *budget == 0 {
            return Err(Error::Invalid(format!(
                "path exceeds {MAX_PATH_SEGMENTS} segment limit"
            )));
        }
        *budget -= 1;
        cmds.push(c);
        Ok(())
    };

    while p.skip_sep() {
        let next = p.peek();
        if let Some(b) = next
            && b.is_ascii_alphabetic()
        {
            cmd = b;
            p.pos += 1;
        } else if cmd == 0 {
            return Err(Error::Invalid(
                "SVG path must start with a command".to_owned(),
            ));
        }

        let rel = cmd.is_ascii_lowercase();
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let x = p.number()?;
                let y = p.number()?;
                cx = if rel { cx + x } else { x };
                cy = if rel { cy + y } else { y };
                sx = cx;
                sy = cy;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                push_cmd(&mut cmds, budget, PathCmd::MoveTo(cx + dx, cy + dy))?;
                // Subsequent coordinate pairs after M/m are implicit L/l.
                cmd = if rel { b'l' } else { b'L' };
            }
            b'L' => {
                let x = p.number()?;
                let y = p.number()?;
                cx = if rel { cx + x } else { x };
                cy = if rel { cy + y } else { y };
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                push_cmd(&mut cmds, budget, PathCmd::LineTo(cx + dx, cy + dy))?;
            }
            b'H' => {
                let x = p.number()?;
                cx = if rel { cx + x } else { x };
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                push_cmd(&mut cmds, budget, PathCmd::LineTo(cx + dx, cy + dy))?;
            }
            b'V' => {
                let y = p.number()?;
                cy = if rel { cy + y } else { y };
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                push_cmd(&mut cmds, budget, PathCmd::LineTo(cx + dx, cy + dy))?;
            }
            b'C' => {
                let (x1, y1) = (p.number()?, p.number()?);
                let (x2, y2) = (p.number()?, p.number()?);
                let (x, y) = (p.number()?, p.number()?);
                let (ax1, ay1, ax2, ay2, ax, ay) = if rel {
                    (cx + x1, cy + y1, cx + x2, cy + y2, cx + x, cy + y)
                } else {
                    (x1, y1, x2, y2, x, y)
                };
                cx = ax;
                cy = ay;
                last_cubic_ctrl = Some((ax2, ay2));
                last_quad_ctrl = None;
                push_cmd(
                    &mut cmds,
                    budget,
                    PathCmd::CubicTo(ax1 + dx, ay1 + dy, ax2 + dx, ay2 + dy, ax + dx, ay + dy),
                )?;
            }
            b'S' => {
                let (ax1, ay1) = last_cubic_ctrl.map_or((cx, cy), |(px, py)| {
                    (2.0_f64.mul_add(cx, -px), 2.0_f64.mul_add(cy, -py))
                });
                let (x2, y2) = (p.number()?, p.number()?);
                let (x, y) = (p.number()?, p.number()?);
                let (ax2, ay2, ax, ay) = if rel {
                    (cx + x2, cy + y2, cx + x, cy + y)
                } else {
                    (x2, y2, x, y)
                };
                cx = ax;
                cy = ay;
                last_cubic_ctrl = Some((ax2, ay2));
                last_quad_ctrl = None;
                push_cmd(
                    &mut cmds,
                    budget,
                    PathCmd::CubicTo(ax1 + dx, ay1 + dy, ax2 + dx, ay2 + dy, ax + dx, ay + dy),
                )?;
            }
            b'Q' => {
                let (x1, y1) = (p.number()?, p.number()?);
                let (x, y) = (p.number()?, p.number()?);
                let (ax1, ay1, ax, ay) = if rel {
                    (cx + x1, cy + y1, cx + x, cy + y)
                } else {
                    (x1, y1, x, y)
                };
                cx = ax;
                cy = ay;
                last_quad_ctrl = Some((ax1, ay1));
                last_cubic_ctrl = None;
                push_cmd(
                    &mut cmds,
                    budget,
                    PathCmd::QuadTo(ax1 + dx, ay1 + dy, ax + dx, ay + dy),
                )?;
            }
            b'T' => {
                let (ax1, ay1) = last_quad_ctrl.map_or((cx, cy), |(px, py)| {
                    (2.0_f64.mul_add(cx, -px), 2.0_f64.mul_add(cy, -py))
                });
                let (x, y) = (p.number()?, p.number()?);
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                cx = ax;
                cy = ay;
                last_quad_ctrl = Some((ax1, ay1));
                last_cubic_ctrl = None;
                push_cmd(
                    &mut cmds,
                    budget,
                    PathCmd::QuadTo(ax1 + dx, ay1 + dy, ax + dx, ay + dy),
                )?;
            }
            b'A' => {
                let rx = p.number()?;
                let ry = p.number()?;
                let x_rot = p.number()?;
                let large_arc = p.flag()?;
                let sweep = p.flag()?;
                let (x, y) = (p.number()?, p.number()?);
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                arc_to_cubics(
                    (cx, cy),
                    (ax, ay),
                    rx,
                    ry,
                    x_rot,
                    large_arc,
                    sweep,
                    dx,
                    dy,
                    &mut cmds,
                    budget,
                )?;
                cx = ax;
                cy = ay;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'Z' => {
                cx = sx;
                cy = sy;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                push_cmd(&mut cmds, budget, PathCmd::Close)?;
                cmd = 0;
            }
            other => {
                return Err(Error::Invalid(format!(
                    "unsupported SVG path command '{}'",
                    char::from(other)
                )));
            }
        }
    }

    Ok(cmds)
}

/// Converts an SVG 1.1 elliptical arc (Appendix F.6.5–F.6.6) into at most 4
/// cubic Bezier curves, handling degenerate radii and coincident endpoints.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "SVG arc parameters and Appendix F.6 conversion"
)]
fn arc_to_cubics(
    (x1, y1): (f64, f64),
    (x2, y2): (f64, f64),
    radius_x: f64,
    radius_y: f64,
    x_axis_rotation_deg: f64,
    large_arc: bool,
    sweep: bool,
    dx: f64,
    dy: f64,
    cmds: &mut Vec<PathCmd>,
    budget: &mut usize,
) -> Result<(), Error> {
    if (x1 - x2).abs() <= f64::EPSILON && (y1 - y2).abs() <= f64::EPSILON {
        return Ok(());
    }
    let mut rx = radius_x.abs();
    let mut ry = radius_y.abs();
    if rx <= 1e-9 || ry <= 1e-9 || !rx.is_finite() || !ry.is_finite() {
        if *budget == 0 {
            return Err(Error::Invalid(format!(
                "path exceeds {MAX_PATH_SEGMENTS} segment limit"
            )));
        }
        *budget -= 1;
        cmds.push(PathCmd::LineTo(x2 + dx, y2 + dy));
        return Ok(());
    }

    let phi = x_axis_rotation_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();

    let mx = (x1 - x2) * 0.5;
    let my = (y1 - y2) * 0.5;
    let x1p = sin_phi.mul_add(my, cos_phi * mx);
    let y1p = cos_phi.mul_add(my, -sin_phi * mx);

    // F.6.6.3: scale up radii if too small to bridge endpoints, using hypot to avoid rx^2*ry^2 overflow.
    let norm_x = x1p / rx;
    let norm_y = y1p / ry;
    let lambda = norm_y.mul_add(norm_y, norm_x * norm_x);
    if !lambda.is_finite() || lambda <= 0.0 {
        if *budget == 0 {
            return Err(Error::Invalid(format!(
                "path exceeds {MAX_PATH_SEGMENTS} segment limit"
            )));
        }
        *budget -= 1;
        cmds.push(PathCmd::LineTo(x2 + dx, y2 + dy));
        return Ok(());
    }
    let lambda_clamped = if lambda > 1.0 {
        let scale = lambda.sqrt();
        rx *= scale;
        ry *= scale;
        1.0
    } else {
        lambda
    };

    // Equivalent to sqrt((rx^2*ry^2 - rx^2*y1p^2 - ry^2*x1p^2) / (rx^2*y1p^2 + ry^2*x1p^2))
    // without multiplying rx^2 * ry^2, preventing f64 overflow on huge radii.
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = sign * (1.0 / lambda_clamped - 1.0).max(0.0).sqrt();
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * -(ry * x1p / rx);

    let cx = sin_phi.mul_add(-cyp, cos_phi * cxp) + f64::midpoint(x1, x2);
    let cy = cos_phi.mul_add(cyp, sin_phi * cxp) + f64::midpoint(y1, y2);

    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;

    let theta1 = vec_angle(1.0, 0.0, ux, uy);
    let mut dtheta = vec_angle(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += TAU;
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 1..=8 finite positive segments"
    )]
    let segs = ((dtheta.abs() / FRAC_PI_2).ceil() as usize).clamp(1, 8);
    #[expect(clippy::cast_precision_loss, reason = "segs is clamped to 1..=8")]
    let delta = dtheta / (segs as f64);
    let alpha = (4.0 / 3.0) * (delta * 0.25).tan();

    for i in 0..segs {
        #[expect(clippy::cast_precision_loss, reason = "i < segs <= 8")]
        let t1 = theta1 + delta * (i as f64);
        let t2 = t1 + delta;
        let (sin1, cos1) = t1.sin_cos();
        let (sin2, cos2) = t2.sin_cos();

        let p1x = cos1 - alpha * sin1;
        let p1y = sin1 + alpha * cos1;
        let p2x = cos2 + alpha * sin2;
        let p2y = sin2 - alpha * cos2;

        let map = |px: f64, py: f64| -> (f64, f64) {
            let ex = rx * px;
            let ey = ry * py;
            (
                sin_phi.mul_add(-ey, cos_phi * ex) + cx + dx,
                cos_phi.mul_add(ey, sin_phi * ex) + cy + dy,
            )
        };
        let (c1x, c1y) = map(p1x, p1y);
        let (c2x, c2y) = map(p2x, p2y);
        let (ex, ey) = if i + 1 == segs {
            (x2 + dx, y2 + dy)
        } else {
            map(cos2, sin2)
        };

        if *budget == 0 {
            return Err(Error::Invalid(format!(
                "path exceeds {MAX_PATH_SEGMENTS} segment limit"
            )));
        }
        *budget -= 1;
        cmds.push(PathCmd::CubicTo(c1x, c1y, c2x, c2y, ex, ey));
    }
    Ok(())
}

fn vec_angle(ux: f64, uy: f64, vx: f64, vy: f64) -> f64 {
    let dot = uy.mul_add(vy, ux * vx);
    let mag = ux.hypot(uy) * vx.hypot(vy);
    if mag <= 0.0 || !mag.is_finite() {
        return 0.0;
    }
    let cos = (dot / mag).clamp(-1.0, 1.0);
    let ang = cos.acos();
    if uy.mul_add(-vx, ux * vy) < 0.0 {
        -ang
    } else if ang.is_nan() {
        PI
    } else {
        ang
    }
}

struct PathParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PathParser<'a> {
    const fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_sep(&mut self) -> bool {
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                return true;
            }
        }
        false
    }

    fn flag(&mut self) -> Result<bool, Error> {
        if !self.skip_sep() {
            return Err(Error::Invalid("unexpected end of SVG path flag".to_owned()));
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                Ok(false)
            }
            Some(b'1') => {
                self.pos += 1;
                Ok(true)
            }
            _ => Err(Error::Invalid("invalid SVG arc flag".to_owned())),
        }
    }

    fn number(&mut self) -> Result<f64, Error> {
        if !self.skip_sep() {
            return Err(Error::Invalid(
                "unexpected end of SVG path number".to_owned(),
            ));
        }
        let start = self.pos;
        if matches!(self.peek(), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        let mut saw_digit = false;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            saw_digit = true;
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                saw_digit = true;
                self.pos += 1;
            }
        }
        if !saw_digit {
            return Err(Error::Invalid("expected number in SVG path".to_owned()));
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let saved = self.pos;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let mut exp_digits = false;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                exp_digits = true;
                self.pos += 1;
            }
            if !exp_digits {
                self.pos = saved;
            }
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| Error::Invalid("non-UTF-8 SVG path".to_owned()))?;
        let val = slice
            .parse::<f64>()
            .map_err(|_| Error::Invalid(format!("invalid SVG number `{slice}`")))?;
        if !val.is_finite() {
            return Err(Error::Invalid("non-finite SVG path coordinate".to_owned()));
        }
        Ok(val)
    }
}
