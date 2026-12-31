//! Conformant SVG renderer over [`ResolvedScene`].
//!
//! Used by `microscope visualizer watch` and conformance tests. Emits resolved
//! inherited fills/strokes (preventing `fill="none"` on unstyled `Text` and
//! closed shapes) and embeds `Image` shapes as base64-encoded PNG `<image>`
//! elements regardless of pixel count.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::png::encode_rgba_png;
use crate::scene::{ResolvedBody, ResolvedScene, ResolvedShape, resolve_scene};
use crate::{Anchor, Color, Drawing, Error, Palette};

/// Renders a [`Drawing`] directly to SVG using `palette`.
pub fn render_drawing_svg(drawing: &Drawing, palette: &Palette) -> Result<String, Error> {
    let scene = resolve_scene(drawing, palette)?;
    render_scene_svg(&scene)
}

/// Renders a normalized [`ResolvedScene`] to an SVG document fragment.
pub fn render_scene_svg(scene: &ResolvedScene) -> Result<String, Error> {
    let mut out = String::with_capacity(4096);
    let _ = write!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\" width=\"{}\" height=\"{}\">",
        scene.width, scene.height, scene.width, scene.height
    );
    if let Some(cap) = &scene.caption {
        let _ = write!(out, "<desc>{}</desc>", escape_xml(cap));
    }
    for shape in &scene.shapes {
        write_shape(&mut out, shape)?;
    }
    out.push_str("</svg>");
    Ok(out)
}

#[expect(
    clippy::too_many_lines,
    reason = "emits SVG elements for all resolved shape variants"
)]
fn write_shape(out: &mut String, shape: &ResolvedShape) -> Result<(), Error> {
    let title_elem = shape
        .title
        .as_deref()
        .map_or_else(String::new, |t| format!("<title>{}</title>", escape_xml(t)));

    match &shape.body {
        ResolvedBody::Layer { opacity, shapes } => {
            let _ = write!(out, "<g opacity=\"{opacity}\">");
            for child in shapes {
                write_shape(out, child)?;
            }
            out.push_str("</g>");
        }
        ResolvedBody::Rect {
            x,
            y,
            width,
            height,
            radius,
        } => {
            let _ = write!(
                out,
                "<rect x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\""
            );
            if let Some(r) = radius {
                let _ = write!(out, " rx=\"{r}\" ry=\"{r}\"");
            }
            write_style_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</rect>");
        }
        ResolvedBody::Circle { x, y, r } => {
            let _ = write!(out, "<circle cx=\"{x}\" cy=\"{y}\" r=\"{r}\"");
            write_style_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</circle>");
        }
        ResolvedBody::Line { x1, y1, x2, y2 } => {
            let _ = write!(out, "<line x1=\"{x1}\" y1=\"{y1}\" x2=\"{x2}\" y2=\"{y2}\"");
            write_style_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</line>");
        }
        ResolvedBody::Polyline { points } => {
            out.push_str("<polyline points=\"");
            write_points(out, points);
            out.push('"');
            write_style_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</polyline>");
        }
        ResolvedBody::Polygon { points } => {
            out.push_str("<polygon points=\"");
            write_points(out, points);
            out.push('"');
            write_style_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</polygon>");
        }
        ResolvedBody::Path { d, .. } => {
            let _ = write!(out, "<path d=\"{}\"", escape_xml(d));
            write_style_attrs(out, shape);
            let _ = write!(out, ">{title_elem}</path>");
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
            let _ = write!(
                out,
                "<text x=\"{x}\" y=\"{y}\" font-size=\"{size}\" font-weight=\"{weight}\""
            );
            if *mono {
                out.push_str(" font-family=\"monospace\"");
            }
            match anchor {
                Anchor::Start => {}
                Anchor::Middle => out.push_str(" text-anchor=\"middle\""),
                Anchor::End => out.push_str(" text-anchor=\"end\""),
            }
            if *middle_baseline {
                out.push_str(" dominant-baseline=\"central\"");
            }
            write_style_attrs(out, shape);
            let _ = write!(out, ">{title_elem}{}</text>", escape_xml(text));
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
            let png = encode_rgba_png(*columns, *rows, pixels)?;
            let b64 = STANDARD.encode(&png);
            let _ = write!(
                out,
                "<image x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\" preserveAspectRatio=\"none\" href=\"data:image/png;base64,{b64}\""
            );
            if !*smooth {
                out.push_str(" style=\"image-rendering:pixelated\"");
            }
            if shape.opacity < 1.0 {
                let _ = write!(out, " opacity=\"{}\"", shape.opacity);
            }
            let _ = write!(out, ">{title_elem}</image>");
        }
    }
    Ok(())
}

fn write_style_attrs(out: &mut String, shape: &ResolvedShape) {
    let _ = write!(out, " fill=\"{}\"", shape.fill.to_css());
    if let Some(stroke) = shape.stroke {
        let _ = write!(out, " stroke=\"{}\"", stroke.to_css());
        if stroke != Color::None {
            let _ = write!(out, " stroke-width=\"{}\"", shape.stroke_width);
        }
    }
    if shape.opacity < 1.0 {
        let _ = write!(out, " opacity=\"{}\"", shape.opacity);
    }
    if !shape.dash.is_empty() {
        out.push_str(" stroke-dasharray=\"");
        for (i, d) in shape.dash.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            let _ = write!(out, "{d}");
        }
        out.push('"');
    }
}

fn write_points(out: &mut String, points: &[f64]) {
    for (i, &[px, py]) in points.as_chunks::<2>().0.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{px},{py}");
    }
}

fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}
