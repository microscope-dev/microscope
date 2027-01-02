//! Drawings, mark lists, and fluent mark builders.

use std::panic::Location;

use crate::{
    Color, Input, Stroke,
    look::{Look, Meaning},
    shapes::Kind,
};

/// What a visualizer returns.
pub struct Drawing {
    pub width: u32,
    pub height: u32,
    pub caption: Option<String>,
    pub marks: Marks,
}

impl Drawing {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            caption: None,
            marks: Marks::new(),
        }
    }

    #[track_caller]
    pub fn add(&mut self, mark: impl Drawable) {
        self.marks.add(mark);
    }
}

/// Marks in the order they were added. Later marks draw on top of earlier ones.
#[derive(Default)]
pub struct Marks {
    pub(crate) all: Vec<(Kind, Look)>,
    pub(crate) wrong: Option<String>,
}

impl Marks {
    pub const fn new() -> Self {
        Self {
            all: Vec::new(),
            wrong: None,
        }
    }

    pub fn reserve(&mut self, additional: usize) {
        self.all.reserve(additional);
    }

    #[track_caller]
    pub fn add(&mut self, mark: impl Drawable) {
        let (kind, look) = mark.parts();
        if self.wrong.is_none() {
            let at = Location::caller();
            self.wrong = match &kind {
                Kind::Group(group) if group.marks.wrong.is_some() => group.marks.wrong.clone(),
                _ => kind
                    .wrong()
                    .or_else(|| look.wrong())
                    .map(|why| format!("{}:{}: {why}", at.file(), at.line())),
            };
        }
        self.all.push((kind, look));
    }

    pub fn len(&self) -> usize {
        self.all.len()
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }
}

/// A shape with a look, a meaning, or both.
pub struct Mark<S> {
    shape: S,
    look: Look,
}

pub trait Shape {
    #[doc(hidden)]
    fn kind(self) -> Kind;
}

/// What a drawing takes.
#[diagnostic::on_unimplemented(
    message = "this `{Self}` can't be added yet: nobody could see it or point at it",
    label = "a shape with no look and no meaning",
    note = "say how it looks with `.fill(color)` or `.stroke(color)`, or what it stands for with `.shows(&value)`"
)]
pub trait Drawable {
    #[doc(hidden)]
    fn parts(self) -> (Kind, Look);
}

impl<S: Shape> Drawable for Mark<S> {
    fn parts(self) -> (Kind, Look) {
        (self.shape.kind(), self.look)
    }
}

impl<S> Mark<S> {
    pub(crate) fn new(shape: S) -> Self {
        Self {
            shape,
            look: Look::default(),
        }
    }

    /// This is a picture of that value.
    pub fn shows(mut self, value: &Input<'_>) -> Self {
        self.look.meaning = Some(Meaning::Value(value.origin()));
        self
    }

    /// Explicitly sets the selection path (for built-ins aggregating rows).
    #[doc(hidden)]
    pub fn shows_path(mut self, path: Option<String>) -> Self {
        self.look.meaning = path.map(|p| Meaning::Value(Some(p)));
        self
    }

    pub fn tooltip(mut self, text: impl Into<String>) -> Self {
        self.look.tooltip = Some(text.into());
        self
    }

    pub fn opacity(mut self, opacity: f64) -> Self {
        self.look.opacity = Some(opacity);
        self
    }

    pub(crate) fn shows_time(mut self, time: std::ops::Range<i128>) -> Self {
        self.look.meaning = Some(Meaning::Time(time));
        self
    }

    pub(crate) fn fill_with(mut self, color: Color) -> Self {
        self.look.fill = Some(color);
        self
    }

    pub(crate) fn stroke_with(mut self, stroke: Stroke) -> Self {
        self.look.stroke = Some(stroke);
        self
    }
}

macro_rules! verbs {
    ($($shape:ident: $($verb:ident)+;)+) => { $($(verbs!(@$verb $shape);)+)+ };

    (@fill $shape:ident) => { verbs!(@both $shape, "Colors the inside.", fill(color: Color) => fill_with(color)); };
    (@stroke $shape:ident) => { verbs!(@both $shape, "Draws the line, or the outline.", stroke(stroke: impl Into<Stroke>) => stroke_with(stroke.into())); };
    (@shows $shape:ident) => { verbs!(@first $shape, "Answers for that value.", shows(value: &Input<'_>) => shows(value)); };
    (@shows_path $shape:ident) => { verbs!(@first $shape, "Answers for a raw path.", shows_path(path: Option<String>) => shows_path(path)); };
    (@tooltip $shape:ident) => { verbs!(@first $shape, "Adds a pointer tooltip.", tooltip(text: impl Into<String>) => tooltip(text)); };

    (@both $shape:ident, $doc:literal, $verb:ident($($arg:tt)*) => $call:ident($($with:tt)*)) => {
        verbs!(@first $shape, $doc, $verb($($arg)*) => $call($($with)*));
        impl Mark<$shape> { #[doc = $doc] pub fn $verb(self, $($arg)*) -> Self { self.$call($($with)*) } }
    };
    (@first $shape:ident, $doc:literal, $verb:ident($($arg:tt)*) => $call:ident($($with:tt)*)) => {
        impl $shape { #[doc = $doc] pub fn $verb(self, $($arg)*) -> Mark<Self> { Mark::new(self).$call($($with)*) } }
    };
}

macro_rules! settings {
    ($($shape:ident: $($set:ident($($arg:ident: $of:ty)?))+;)+) => { $(impl Mark<$shape> {
        $(#[doc = concat!("As `", stringify!($shape), "::", stringify!($set), "`.")]
        pub fn $set(self $(, $arg: $of)?) -> Self { Self { shape: self.shape.$set($($arg)?), ..self } })+
    })+ };
}

use crate::{Anchor, Circle, Dot, Group, Image, Line, Path, Polygon, Rect, Text};
settings! {
    Rect: rounded(corner: f64);
    Dot: size(size: f64);
    Line: arrow();
    Text: anchor(anchor: Anchor) size(size: f64) weight(weight: u16) mono() bold();
    Image: smooth();
}
verbs! {
    Rect: fill stroke shows shows_path tooltip;
    Circle: fill stroke shows shows_path tooltip;
    Polygon: fill stroke shows shows_path tooltip;
    Path: fill stroke shows shows_path tooltip;
    Dot: fill stroke shows shows_path tooltip;
    Line: stroke shows shows_path tooltip;
    Text: fill shows shows_path tooltip;
    Image: shows shows_path tooltip;
    Group: shows shows_path tooltip;
}
