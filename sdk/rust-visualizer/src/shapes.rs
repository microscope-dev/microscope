//! Geometric shapes that compose marks.

use std::ops::Range;

use crate::{Drawable, Mark, Marks, Pixels, Shape, look::Look};

/// A box, from its left edge to its right and from its top to its bottom.
#[derive(Clone)]
pub struct Rect {
    pub x: Range<f64>,
    pub y: Range<f64>,
    pub(crate) corner: f64,
}

pub struct Circle {
    pub(crate) center: [f64; 2],
    pub(crate) radius: f64,
}

pub struct Polygon(pub(crate) Vec<[f64; 2]>);

/// A marker, by its middle.
pub struct Dot {
    pub(crate) at: [f64; 2],
    pub(crate) size: f64,
}

pub struct Line {
    pub(crate) points: Vec<[f64; 2]>,
    pub(crate) arrow: bool,
}

pub struct Text {
    pub(crate) at: [f64; 2],
    pub(crate) text: String,
    pub(crate) anchor: Anchor,
    pub(crate) size: f64,
    pub(crate) weight: u16,
    pub(crate) mono: bool,
}

/// Which part of the text sits on its point. `Left`, `Center` and `Right` are halfway up it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Anchor {
    #[default]
    Left,
    Center,
    Right,
    BaselineLeft,
    BaselineCenter,
    BaselineRight,
}

impl Rect {
    pub fn new(x: Range<f64>, y: Range<f64>) -> Self {
        Self { x, y, corner: 0.0 }
    }

    pub fn rounded(self, corner: f64) -> Self {
        Self { corner, ..self }
    }

    /// From left to right, this box is that stretch of time, in nanoseconds.
    pub fn shows_time(self, time: Range<i128>) -> Mark<Self> {
        Mark::new(self).shows_time(time)
    }
}

impl Circle {
    pub fn new(center: [f64; 2], radius: f64) -> Self {
        Self { center, radius }
    }
}

impl Polygon {
    pub fn new(points: Vec<[f64; 2]>) -> Self {
        Self(points)
    }
}

impl Dot {
    /// 8 pixels across, unless it says otherwise.
    pub fn new(at: [f64; 2]) -> Self {
        Self { at, size: 8.0 }
    }

    pub fn size(self, size: f64) -> Self {
        Self { size, ..self }
    }
}

impl Line {
    pub fn new(from: [f64; 2], to: [f64; 2]) -> Self {
        Self::through(vec![from, to])
    }

    pub fn through(points: Vec<[f64; 2]>) -> Self {
        Self {
            points,
            arrow: false,
        }
    }

    /// Puts an arrowhead at its end.
    pub fn arrow(self) -> Self {
        Self {
            arrow: true,
            ..self
        }
    }
}

impl Text {
    /// To the right of its point and 12 pixels high, unless it says otherwise.
    pub fn new(at: [f64; 2], text: impl Into<String>) -> Self {
        Self {
            at,
            text: text.into(),
            anchor: Anchor::default(),
            size: 12.0,
            weight: 0,
            mono: false,
        }
    }

    pub fn anchor(self, anchor: Anchor) -> Self {
        Self { anchor, ..self }
    }

    pub fn size(self, size: f64) -> Self {
        Self { size, ..self }
    }

    pub fn mono(self) -> Self {
        Self { mono: true, ..self }
    }

    pub fn bold(self) -> Self {
        Self {
            weight: 700,
            ..self
        }
    }

    pub fn weight(self, weight: u16) -> Self {
        Self { weight, ..self }
    }
}

/// An outline with curves in it.
pub struct Path(pub(crate) PathData);

pub(crate) enum PathData {
    Steps(Vec<Step>),
    Raw(String),
}

pub(crate) enum Step {
    Move([f64; 2]),
    Line([f64; 2]),
    Curve([[f64; 2]; 3]),
    Arc {
        radius: f64,
        large: bool,
        clockwise: bool,
        to: [f64; 2],
    },
    Close,
}

impl Path {
    pub fn new(start: [f64; 2]) -> Self {
        Self(PathData::Steps(vec![Step::Move(start)]))
    }

    /// Builds a path directly from an SVG path `d` string.
    pub fn raw(d: impl Into<String>) -> Self {
        Self(PathData::Raw(d.into()))
    }

    fn then(mut self, step: Step) -> Self {
        if let PathData::Steps(ref mut steps) = self.0 {
            steps.push(step);
        }
        self
    }

    pub fn jump(self, to: [f64; 2]) -> Self {
        self.then(Step::Move(to))
    }

    pub fn line(self, to: [f64; 2]) -> Self {
        self.then(Step::Line(to))
    }

    pub fn curve(self, first: [f64; 2], second: [f64; 2], to: [f64; 2]) -> Self {
        self.then(Step::Curve([first, second, to]))
    }

    /// Part of a circle around `center`, by `turn` radians. Positive is clockwise. At most one whole turn.
    pub fn arc(mut self, center: [f64; 2], turn: f64) -> Self {
        if let PathData::Steps(ref mut steps) = self.0 {
            let from = steps.iter().rev().find_map(|step| match step {
                Step::Move(p)
                | Step::Line(p)
                | Step::Arc { to: p, .. }
                | Step::Curve([_, _, p]) => Some(*p),
                Step::Close => None,
            });
            let [x, y] = from.unwrap_or(center);
            let (dx, dy) = (x - center[0], y - center[1]);
            for part in [0.5, 1.0] {
                let (sin, cos) = (turn * part).sin_cos();
                steps.push(Step::Arc {
                    radius: dx.hypot(dy),
                    large: false,
                    clockwise: turn > 0.0,
                    to: [
                        center[0] + dx * cos - dy * sin,
                        center[1] + dx * sin + dy * cos,
                    ],
                });
            }
        }
        self
    }

    pub fn close(self) -> Self {
        self.then(Step::Close)
    }
}

/// Pixels, stretched over a box. Already something to look at, so it needs no fill.
pub struct Image {
    pub(crate) over: Rect,
    pub(crate) pixels: Pixels,
    pub(crate) smooth: bool,
}

impl Image {
    pub fn new(over: Rect, pixels: &Pixels) -> Self {
        Self {
            over,
            pixels: pixels.clone(),
            smooth: false,
        }
    }

    pub fn smooth(self) -> Self {
        Self {
            smooth: true,
            ..self
        }
    }
}

/// Marks that move together.
pub struct Group {
    pub(crate) at: [f64; 2],
    pub(crate) marks: Marks,
}

impl Group {
    pub fn new(at: [f64; 2], marks: Marks) -> Self {
        Self { at, marks }
    }
}

macro_rules! kinds {
    ($($shape:ident)+) => {
        #[doc(hidden)]
        pub enum Kind { $($shape($shape)),+ }
        $(impl Shape for $shape { fn kind(self) -> Kind { Kind::$shape(self) } })+
    };
}
kinds!(Rect Circle Polygon Path Dot Line Text Image Group);

impl Drawable for Image {
    fn parts(self) -> (Kind, Look) {
        (self.kind(), Look::default())
    }
}

impl Drawable for Group {
    fn parts(self) -> (Kind, Look) {
        (self.kind(), Look::default())
    }
}

fn run(what: &str, r: &Range<f64>) -> Option<String> {
    if !r.start.is_finite() || !r.end.is_finite() {
        Some(format!(
            "{what} runs from {} to {}, and both must be finite",
            r.start, r.end
        ))
    } else if r.start > r.end {
        Some(format!(
            "{what} runs backwards, from {} to {}",
            r.start, r.end
        ))
    } else {
        None
    }
}

pub(crate) fn point(what: &str, p: &[f64]) -> Option<String> {
    let ok = p.iter().all(|v| v.is_finite());
    (!ok).then(|| format!("{what} is at {p:?}, and must be finite"))
}

pub(crate) fn positive(what: &str, v: f64) -> Option<String> {
    let ok = v.is_finite() && v > 0.0;
    (!ok).then(|| format!("{what} is {v}, and must be more than 0"))
}

fn points<'p>(what: &str, all: impl Iterator<Item = &'p [f64]>) -> Option<String> {
    all.enumerate()
        .find_map(|(i, p)| point(&format!("point {i} of a {what}"), p))
}

impl Kind {
    pub(crate) fn wrong(&self) -> Option<String> {
        let rect = |what: &str, r: &Rect| {
            run(&format!("a {what}'s x"), &r.x).or_else(|| run(&format!("a {what}'s y"), &r.y))
        };
        match self {
            Self::Rect(r) => rect("rect", r),
            Self::Circle(c) => {
                let radius = || {
                    (!(c.radius.is_finite() && c.radius >= 0.0)).then(|| {
                        format!("a circle's radius is {}, and can't be negative", c.radius)
                    })
                };
                point("a circle", &c.center).or_else(radius)
            }
            Self::Polygon(p) => points("polygon", p.0.iter().map(|p| &p[..])),
            Self::Path(p) => match &p.0 {
                PathData::Steps(steps) => steps.iter().find_map(|step| match step {
                    Step::Move(p) | Step::Line(p) | Step::Arc { to: p, .. } => point("a path", p),
                    Step::Curve(all) => all.iter().find_map(|p| point("a path", p)),
                    Step::Close => None,
                }),
                PathData::Raw(_) => None,
            },
            Self::Image(i) => rect("image", &i.over).or_else(|| i.pixels.wrong()),
            Self::Group(g) => point("a group", &g.at),
            Self::Dot(d) => point("a dot", &d.at).or_else(|| positive("a dot's size", d.size)),
            Self::Line(l) => {
                let short = (l.points.len() < 2)
                    .then(|| format!("a line needs 2 points, and has {}", l.points.len()));
                short.or_else(|| points("line", l.points.iter().map(|p| &p[..])))
            }
            Self::Text(t) => point(&format!("the text {:?}", t.text), &t.at)
                .or_else(|| positive("a text's size", t.size)),
        }
    }
}

impl Look {
    pub(crate) fn wrong(&self) -> Option<String> {
        use crate::look::Meaning;
        let stroke = self
            .stroke
            .as_ref()
            .and_then(|s| positive("a stroke's width", s.width));
        let opacity = || {
            self.opacity
                .filter(|v| !(0.0..=1.0).contains(v))
                .map(|v| format!("an opacity is {v}, and runs from 0 to 1"))
        };
        let time = || match &self.meaning {
            Some(Meaning::Time(t)) if t.start >= t.end => Some(format!(
                "time runs from {} to {}, and must run forwards",
                t.start, t.end
            )),
            _ => None,
        };
        stroke.or_else(opacity).or_else(time)
    }
}
