//! Direct `microscope_visual_v1` binary encoder for marks and controls.

use crate::{
    Color, Drawing, Rect, Result,
    look::{Look, Meaning},
    shapes::{Anchor, Kind, PathData, Step},
    wire_spec::{MAX_SIDE_U32, answer_tag, meaning_tag, shape_tag},
};

impl Drawing {
    pub(crate) fn encode(self) -> Result<Vec<u8>> {
        let Self {
            width,
            height,
            caption,
            marks,
        } = self;
        if let Some(wrong) = marks.wrong {
            return Err(wrong);
        }
        if ![width, height]
            .iter()
            .all(|side| (1..=MAX_SIDE_U32).contains(side))
        {
            return Err(format!(
                "the drawing is {width} × {height}, and each side must be 1 to {MAX_SIDE_U32}"
            ));
        }

        let mut est_cap = 64 + marks.all.len().saturating_mul(64);
        for (kind, _) in &marks.all {
            if let Kind::Image(img) = kind {
                est_cap = est_cap.saturating_add(img.pixels.0.rgba.len());
            }
        }
        let mut buf = Vec::with_capacity(est_cap);
        buf.push(answer_tag::DRAWING);
        let mut w = Writer(buf);
        w.floats(&[f64::from(width), f64::from(height)]);
        w.maybe(caption.as_deref(), |w, s| w.str(s));
        write_marks(&mut w, marks.all);
        Ok(w.0)
    }
}

fn write_marks(w: &mut Writer, marks: Vec<(Kind, Look)>) {
    // Count arrowed lines without copying every mark into a second Vec.
    let arrow_count = marks
        .iter()
        .filter(|(kind, look)| {
            matches!(kind, Kind::Line(line) if line.arrow && line.points.len() >= 2)
                && look.stroke.is_some()
        })
        .count();

    w.count(marks.len() + arrow_count);
    for (kind, look) in marks {
        if let Kind::Line(ref line) = kind
            && line.arrow
            && let (Some(stroke), [.., a, b]) = (&look.stroke, &line.points[..])
        {
            let tri = head(*a, *b, stroke.width).to_vec();
            write_mark(
                w,
                Kind::Polygon(crate::Polygon(tri)),
                Look {
                    fill: Some(stroke.color),
                    opacity: look.opacity,
                    ..Look::default()
                },
            );
        }
        write_mark(w, kind, look);
    }
}

fn write_mark(w: &mut Writer, kind: Kind, look: Look) {
    let Look {
        fill,
        stroke,
        opacity,
        meaning,
        tooltip,
    } = look;

    // Fast path for the common invisible row-hit Rect mark emitted once per row
    // in dense flamegraphs/tables/waterfalls (avoids 9 individual header calls in wasmi).
    if fill.is_none()
        && stroke.is_none()
        && opacity.is_none()
        && tooltip.is_none()
        && let (Some(Meaning::Value(Some(path))), Kind::Rect(r)) = (&meaning, &kind)
        && path.starts_with("rows[")
    {
        // fill=None(0), stroke=None(0), stroke_width=None(0), opacity=None(0),
        // dashes_count=0(4 bytes), tooltip=None(0), meaning=SHOWS(1)
        w.0.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, meaning_tag::SHOWS]);
        w.str(path);
        w.byte(shape_tag::RECT);
        let mut rect_bytes = [0u8; 40];
        rect_bytes[0..8].copy_from_slice(&r.x.start.to_le_bytes());
        rect_bytes[8..16].copy_from_slice(&r.y.start.to_le_bytes());
        rect_bytes[16..24].copy_from_slice(&(r.x.end - r.x.start).to_le_bytes());
        rect_bytes[24..32].copy_from_slice(&(r.y.end - r.y.start).to_le_bytes());
        rect_bytes[32..40].copy_from_slice(&r.corner.to_le_bytes());
        w.0.extend_from_slice(&rect_bytes);
        return;
    }

    let seen = fill.is_some() || stroke.is_some();
    let closed = matches!(
        kind,
        Kind::Rect(_) | Kind::Circle(_) | Kind::Polygon(_) | Kind::Path(_) | Kind::Dot(_)
    );
    let is_time = matches!(meaning, Some(Meaning::Time(_)));
    let is_invisible_row_hit =
        !seen && matches!(&meaning, Some(Meaning::Value(Some(p))) if p.starts_with("rows["));

    let resolved_fill = if let Some(color) = fill {
        Some(color)
    } else if closed && !is_time && !is_invisible_row_hit {
        Some(if seen {
            Color::NONE
        } else {
            Color::TRANSPARENT
        })
    } else {
        None
    };

    w.maybe(resolved_fill, |w, c| w.u32(c.0));
    w.maybe(stroke.as_ref(), |w, s| w.u32(s.color.0));
    w.maybe(
        stroke.as_ref().filter(|s| s.width != 1.0).map(|s| s.width),
        |w, v| w.floats(&[v]),
    );
    w.maybe(opacity, |w, v| w.floats(&[v]));
    if let Some(ref s) = stroke {
        w.points(&s.dashes);
    } else {
        w.count(0);
    }
    w.maybe(tooltip.as_deref(), |w, s| w.str(s));

    match meaning {
        None | Some(Meaning::Value(None)) => w.byte(meaning_tag::NONE),
        Some(Meaning::Value(Some(path))) => {
            w.byte(meaning_tag::SHOWS);
            w.str(&path);
        }
        Some(Meaning::Time(range)) => {
            w.byte(meaning_tag::TIME);
            w.i128(range.start);
            w.i128(range.end);
        }
    }

    match kind {
        Kind::Rect(r) => {
            w.byte(shape_tag::RECT);
            w.floats(&[
                r.x.start,
                r.y.start,
                r.x.end - r.x.start,
                r.y.end - r.y.start,
                r.corner,
            ]);
        }
        Kind::Circle(c) => {
            w.byte(shape_tag::CIRCLE);
            w.floats(&[c.center[0], c.center[1], c.radius]);
        }
        Kind::Dot(d) => {
            w.byte(shape_tag::CIRCLE);
            w.floats(&[d.at[0], d.at[1], d.size / 2.0]);
        }
        Kind::Line(line) => match &line.points[..] {
            [a, b] => {
                w.byte(shape_tag::LINE);
                w.floats(&[a[0], a[1], b[0], b[1]]);
            }
            all => {
                w.byte(shape_tag::POLYLINE);
                let flat: Vec<f64> = all.iter().flat_map(|p| *p).collect();
                w.points(&flat);
            }
        },
        Kind::Polygon(p) => {
            w.byte(shape_tag::POLYGON);
            let flat: Vec<f64> = p.0.iter().flat_map(|p| *p).collect();
            w.points(&flat);
        }
        Kind::Path(p) => {
            w.byte(shape_tag::PATH);
            let d = match p.0 {
                PathData::Steps(steps) => path_string(&steps),
                PathData::Raw(raw) => raw,
            };
            w.str(&d);
        }
        Kind::Text(t) => {
            w.byte(shape_tag::TEXT);
            w.floats(&[t.at[0], t.at[1]]);
            w.str(&t.text);
            w.floats(&[t.size]);
            w.u32(u32::from(t.weight));
            let anchor_code: u8 = match t.anchor {
                Anchor::Left | Anchor::BaselineLeft => 0,
                Anchor::Center | Anchor::BaselineCenter => 1,
                Anchor::Right | Anchor::BaselineRight => 2,
            };
            let middle = matches!(t.anchor, Anchor::Left | Anchor::Center | Anchor::Right);
            let flags = u8::from(t.mono) | (anchor_code << 1) | (u8::from(middle) << 3);
            w.byte(flags);
        }
        Kind::Group(group) => {
            w.byte(shape_tag::GROUP);
            w.floats(&[group.at[0], group.at[1]]);
            write_marks(w, group.marks.all);
        }
        Kind::Image(img) => {
            let Rect { x, y, .. } = img.over;
            w.byte(shape_tag::IMAGE);
            w.floats(&[x.start, y.start, x.end - x.start, y.end - y.start]);
            w.count(img.pixels.0.columns);
            w.count(img.pixels.rows());
            w.byte(u8::from(img.smooth));
            w.bytes(&img.pixels.0.rgba);
        }
    }
}

fn head(from: [f64; 2], to: [f64; 2], width: f64) -> [[f64; 2]; 3] {
    let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
    let length = dx.hypot(dy).max(1e-9);
    let (ux, uy, size) = (dx / length, dy / length, 4.0 + width * 2.0);
    let back = [to[0] - ux * size, to[1] - uy * size];
    let half = size / 2.0;
    [
        to,
        [back[0] - uy * half, back[1] + ux * half],
        [back[0] + uy * half, back[1] - ux * half],
    ]
}

fn path_string(steps: &[Step]) -> String {
    let p = |[x, y]: [f64; 2]| format!("{x} {y}");
    let step = |step: &Step| match step {
        Step::Move(to) => format!("M{}", p(*to)),
        Step::Line(to) => format!("L{}", p(*to)),
        Step::Curve([a, b, to]) => format!("C{} {} {}", p(*a), p(*b), p(*to)),
        Step::Arc {
            radius,
            large,
            clockwise,
            to,
        } => format!(
            "A{radius} {radius} 0 {} {} {}",
            u8::from(*large),
            u8::from(*clockwise),
            p(*to)
        ),
        Step::Close => "Z".to_owned(),
    };
    steps.iter().map(step).collect()
}

pub(crate) struct Writer(pub Vec<u8>);

impl Writer {
    pub fn byte(&mut self, b: u8) {
        self.0.push(b);
    }

    pub fn u32(&mut self, n: u32) {
        self.0.extend_from_slice(&n.to_le_bytes());
    }

    pub fn count(&mut self, n: usize) {
        self.u32(n as u32);
    }

    pub fn i128(&mut self, v: i128) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn floats(&mut self, all: &[f64]) {
        for v in all {
            self.0.extend_from_slice(&v.to_le_bytes());
        }
    }

    pub fn points(&mut self, all: &[f64]) {
        self.count(all.len());
        self.floats(all);
    }

    pub fn bytes(&mut self, b: &[u8]) {
        self.count(b.len());
        self.0.extend_from_slice(b);
    }

    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    pub fn maybe<T>(&mut self, value: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.byte(u8::from(value.is_some()));
        if let Some(value) = value {
            write(self, value);
        }
    }
}
