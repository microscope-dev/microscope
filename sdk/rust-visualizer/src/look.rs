//! Visual styling, pixel grids, and semantic meaning attached to marks.

use std::rc::Rc;

use crate::Color;

/// A line's color, width and dashes, in pixels. One pixel wide and solid unless it says otherwise.
#[derive(Clone)]
pub struct Stroke {
    pub(crate) color: Color,
    pub(crate) width: f64,
    pub(crate) dashes: Vec<f64>,
}

impl Stroke {
    pub fn new(color: Color) -> Self {
        Self {
            color,
            width: 1.0,
            dashes: Vec::new(),
        }
    }

    pub fn width(self, width: f64) -> Self {
        Self { width, ..self }
    }

    pub fn dashes(self, dashes: &[f64]) -> Self {
        Self {
            dashes: dashes.to_vec(),
            ..self
        }
    }
}

impl From<Color> for Stroke {
    fn from(color: Color) -> Self {
        Self::new(color)
    }
}

/// A grid of pixels, for an `Image`. A copy is free.
#[derive(Clone)]
pub struct Pixels(pub(crate) Rc<Grid>);

pub(crate) struct Grid {
    pub columns: usize,
    pub rgba: Vec<u8>,
}

impl Pixels {
    /// Four bytes a pixel (RGBA), row by row from the top left.
    pub fn rgba(columns: usize, bytes: impl Into<Vec<u8>>) -> Self {
        Self(Rc::new(Grid {
            columns,
            rgba: bytes.into(),
        }))
    }

    /// A color for each pixel, row by row from the top left.
    pub fn colors(columns: usize, colors: impl IntoIterator<Item = Color>) -> Self {
        let bytes = colors.into_iter().flat_map(|color| {
            let [r, g, b] = color.channels();
            [r, g, b, 255]
        });
        Self::rgba(columns, bytes.collect::<Vec<u8>>())
    }

    pub(crate) fn rows(&self) -> usize {
        self.0.rgba.len() / 4 / self.0.columns.max(1)
    }

    pub(crate) fn wrong(&self) -> Option<String> {
        let Grid { columns, rgba } = &*self.0;
        let bad = *columns == 0 || rgba.is_empty() || rgba.len() % (columns * 4) != 0;
        bad.then(|| format!("{} bytes are not rows of {columns} pixels", rgba.len()))
    }
}

pub enum Meaning {
    Value(Option<String>),
    Time(std::ops::Range<i128>),
}

#[derive(Default)]
pub struct Look {
    pub fill: Option<Color>,
    pub stroke: Option<Stroke>,
    pub opacity: Option<f64>,
    pub meaning: Option<Meaning>,
    pub tooltip: Option<String>,
}
