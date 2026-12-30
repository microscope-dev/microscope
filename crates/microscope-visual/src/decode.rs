//! Untrusted display-list decoder and validator for `microscope_visual_v1`.
//!
//! Enforces every geometric, color, path-grammar, budget, control, and
//! trailing-byte invariant, and derives dashboard `bands` and `time_axis` from
//! marks on the host side.

use std::collections::BTreeSet;

use crate::wire_spec::{answer_tag, control_tag, meaning_tag, shape_tag};
use crate::{
    Error, MAX_CHARACTERS, MAX_CHOICES, MAX_CONTROL_NAME, MAX_CONTROLS, MAX_DEPTH, MAX_PATH,
    MAX_PIXELS, MAX_POINTS, MAX_SELECT_PATH, MAX_SHAPES, MAX_SIDE, MAX_TEXT,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Rgb(u8, u8, u8),
    None,
    Transparent,
}

impl Color {
    #[must_use]
    pub fn to_css(self) -> String {
        match self {
            Self::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            Self::None => "none".to_owned(),
            Self::Transparent => "transparent".to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    Start,
    Middle,
    End,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    Slider {
        name: String,
        least: f64,
        most: f64,
        now: f64,
    },
    Toggle {
        name: String,
        now: bool,
    },
    Choice {
        name: String,
        options: Vec<String>,
        now: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeAxis {
    pub from_ns: i128,
    pub to_ns: i128,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Band {
    pub top: f64,
    pub end: f64,
    pub spans: Vec<(f64, f64, usize)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShapeBody {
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
    },
    Text {
        x: f64,
        y: f64,
        text: String,
        size: Option<f64>,
        weight: Option<u16>,
        mono: bool,
        anchor: Anchor,
        middle_baseline: bool,
    },
    Group {
        x: f64,
        y: f64,
        shapes: Vec<Shape>,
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
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub body: ShapeBody,
    pub fill: Option<Color>,
    pub stroke: Option<Color>,
    pub stroke_width: Option<f64>,
    pub opacity: Option<f64>,
    pub dash: Vec<f64>,
    pub title: Option<String>,
    pub select: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Drawing {
    pub width: f64,
    pub height: f64,
    pub caption: Option<String>,
    pub time_axis: Option<TimeAxis>,
    pub bands: Option<Vec<Band>>,
    pub shapes: Vec<Shape>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Payload {
    Drawing(Drawing),
    Error(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub controls: Vec<Control>,
    pub payload: Payload,
}

enum Meaning {
    None,
    Shows(String),
    Time(i128, i128),
}

struct Totals {
    shapes: usize,
    pixels: usize,
    points: usize,
    characters: usize,
}

pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    eof_msg: &'static str,
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(bytes: &'a [u8], eof_msg: &'static str) -> Self {
        Self {
            bytes,
            at: 0,
            eof_msg,
        }
    }

    pub(crate) const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.at)
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| Error::Invalid(self.eof_msg.to_owned()))?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or_else(|| Error::Invalid(self.eof_msg.to_owned()))?;
        self.at = end;
        Ok(slice)
    }

    pub(crate) fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn flag(&mut self, what: &str) -> Result<bool, Error> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(Error::Invalid(format!("{what} must be 0 or 1, not {b}"))),
        }
    }

    pub(crate) fn u32(&mut self) -> Result<u32, Error> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn f64(&mut self) -> Result<f64, Error> {
        let b = self.take(8)?;
        Ok(f64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub(crate) fn i128(&mut self) -> Result<i128, Error> {
        let b = self.take(16)?;
        Ok(i128::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
            b[14], b[15],
        ]))
    }

    pub(crate) fn u128(&mut self) -> Result<u128, Error> {
        let b = self.take(16)?;
        Ok(u128::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
            b[14], b[15],
        ]))
    }

    fn text(&mut self, max_len: usize, what: &str) -> Result<String, Error> {
        let len = self.u32()? as usize;
        if len > max_len {
            return Err(Error::Invalid(format!(
                "{what} is {len} bytes, past the {max_len}-byte limit"
            )));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| Error::Invalid(format!("{what} is not valid UTF-8")))
    }

    fn maybe<T>(
        &mut self,
        what: &str,
        f: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        if self.flag(what)? {
            Ok(Some(f(self)?))
        } else {
            Ok(None)
        }
    }

    fn color(&mut self, what: &str) -> Result<Color, Error> {
        let raw = self.u32()?;
        match raw >> 24 {
            0 => Ok(Color::Rgb(
                ((raw >> 16) & 0xff) as u8,
                ((raw >> 8) & 0xff) as u8,
                (raw & 0xff) as u8,
            )),
            1 if raw.trailing_zeros() >= 24 => Ok(Color::None),
            2 if raw.trailing_zeros() >= 24 => Ok(Color::Transparent),
            _ => Err(Error::Invalid(format!("{what} has invalid color {raw:#x}"))),
        }
    }
}

/// Decodes and validates a `microscope_visual_v1` guest answer.
///
/// Pass `row_count = Some(n)` for dashboard panels so the host derives `bands`
/// and `time_axis` from marks, or `None` for debugger drawings.
pub fn decode_answer(bytes: &[u8], row_count: Option<usize>) -> Result<Answer, Error> {
    let mut r = Reader::new(bytes, "the answer ends early");
    let mut controls = Vec::new();

    let mut tag = r.byte()?;
    if tag == answer_tag::CONTROLS {
        let count = r.u32()? as usize;
        if count > MAX_CONTROLS {
            return Err(Error::Invalid(format!(
                "too many controls: {count} (limit {MAX_CONTROLS})"
            )));
        }
        let mut seen = BTreeSet::new();
        for _ in 0..count {
            let control = read_control(&mut r, &mut seen)?;
            controls.push(control);
        }
        tag = r.byte()?;
    }

    match tag {
        answer_tag::ERROR => {
            let rest = r.take(r.remaining())?;
            if rest.len() > MAX_TEXT {
                return Err(Error::Invalid(format!(
                    "error message is {} bytes, past the {MAX_TEXT}-byte limit",
                    rest.len()
                )));
            }
            let message = std::str::from_utf8(rest)
                .map(str::to_owned)
                .map_err(|_| Error::Invalid("error message is not valid UTF-8".to_owned()))?;
            Ok(Answer {
                controls,
                payload: Payload::Error(message),
            })
        }
        answer_tag::DRAWING => {
            let drawing = read_drawing(&mut r, row_count)?;
            if r.remaining() != 0 {
                return Err(Error::Invalid(format!(
                    "{} trailing byte(s) after drawing",
                    r.remaining()
                )));
            }
            Ok(Answer {
                controls,
                payload: Payload::Drawing(drawing),
            })
        }
        other => Err(Error::Invalid(format!("unknown answer tag {other}"))),
    }
}

fn read_control(r: &mut Reader<'_>, seen: &mut BTreeSet<String>) -> Result<Control, Error> {
    let name = r.text(MAX_CONTROL_NAME, "control name")?;
    if name.trim().is_empty() {
        return Err(Error::Invalid("control name cannot be empty".to_owned()));
    }
    if !seen.insert(name.clone()) {
        return Err(Error::Invalid(format!("duplicate control `{name}`")));
    }
    match r.byte()? {
        control_tag::SLIDER => {
            let least = r.f64()?;
            let most = r.f64()?;
            let now = r.f64()?;
            if !(least.is_finite()
                && most.is_finite()
                && now.is_finite()
                && least < most
                && (least..=most).contains(&now))
            {
                return Err(Error::Invalid(format!(
                    "slider `{name}` has invalid range {least}..={most} at {now}"
                )));
            }
            Ok(Control::Slider {
                name,
                least,
                most,
                now,
            })
        }
        control_tag::TOGGLE => {
            let now = r.flag("toggle value")?;
            Ok(Control::Toggle { name, now })
        }
        control_tag::CHOICE => {
            let now = r.u32()? as usize;
            let count = r.u32()? as usize;
            if count == 0 || count > MAX_CHOICES {
                return Err(Error::Invalid(format!(
                    "choice `{name}` must have 1 to {MAX_CHOICES} options, not {count}"
                )));
            }
            if now >= count {
                return Err(Error::Invalid(format!(
                    "choice `{name}` selects option {now} of {count}"
                )));
            }
            let mut options = Vec::with_capacity(count);
            for _ in 0..count {
                options.push(r.text(MAX_CONTROL_NAME, "choice option")?);
            }
            Ok(Control::Choice { name, options, now })
        }
        other => Err(Error::Invalid(format!(
            "control `{name}` has unknown kind {other}"
        ))),
    }
}

fn read_drawing(r: &mut Reader<'_>, row_count: Option<usize>) -> Result<Drawing, Error> {
    let width = check_side(r.f64()?, "drawing width")?;
    let height = check_side(r.f64()?, "drawing height")?;
    let mut totals = Totals {
        shapes: 0,
        pixels: 0,
        points: 0,
        characters: 0,
    };
    let caption = r.maybe("caption flag", |r| r.text(MAX_TEXT, "caption"))?;
    if let Some(ref text) = caption {
        add_chars(&mut totals, text.len())?;
    }

    let mut time_axis: Option<TimeAxis> = None;
    let mut targets: Option<Vec<([f64; 4], usize)>> = row_count.map(|_| Vec::new());

    let shapes = read_marks(
        r,
        0,
        width,
        row_count,
        &mut totals,
        &mut time_axis,
        &mut targets,
    )?;

    let bands = targets.and_then(|targets| {
        if targets.is_empty() {
            None
        } else {
            Some(build_bands(targets))
        }
    });

    Ok(Drawing {
        width,
        height,
        caption,
        time_axis,
        bands,
        shapes,
    })
}

fn read_marks(
    r: &mut Reader<'_>,
    depth: usize,
    drawing_width: f64,
    row_count: Option<usize>,
    totals: &mut Totals,
    time_axis: &mut Option<TimeAxis>,
    targets: &mut Option<Vec<([f64; 4], usize)>>,
) -> Result<Vec<Shape>, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Invalid(format!(
            "groups nest deeper than {MAX_DEPTH}"
        )));
    }
    let count = r.u32()? as usize;
    if count > MAX_SHAPES {
        return Err(Error::Invalid(format!(
            "drawing holds {count} shapes, past the {MAX_SHAPES} limit"
        )));
    }
    let mut shapes = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        if let Some(shape) = read_mark(
            r,
            depth,
            drawing_width,
            row_count,
            totals,
            time_axis,
            targets,
        )? {
            shapes.push(shape);
        }
    }
    Ok(shapes)
}

#[expect(clippy::too_many_lines, reason = "decodes all 9 mark shapes inline")]
fn read_mark(
    r: &mut Reader<'_>,
    depth: usize,
    drawing_width: f64,
    row_count: Option<usize>,
    totals: &mut Totals,
    time_axis: &mut Option<TimeAxis>,
    targets: &mut Option<Vec<([f64; 4], usize)>>,
) -> Result<Option<Shape>, Error> {
    totals.shapes = totals.shapes.saturating_add(1);
    if totals.shapes > MAX_SHAPES {
        return Err(Error::Invalid(format!(
            "drawing exceeds {MAX_SHAPES} shapes"
        )));
    }

    let fill = r.maybe("fill flag", |r| r.color("fill"))?;
    let stroke = r.maybe("stroke flag", |r| r.color("stroke"))?;
    let stroke_width = r.maybe("stroke width flag", |r| {
        let w = r.f64()?;
        if !w.is_finite() || w <= 0.0 {
            return Err(Error::Invalid(format!("invalid stroke width {w}")));
        }
        Ok(w)
    })?;
    let opacity = r.maybe("opacity flag", |r| {
        let o = r.f64()?;
        if !o.is_finite() || !(0.0..=1.0).contains(&o) {
            return Err(Error::Invalid(format!("invalid opacity {o}")));
        }
        Ok(o)
    })?;

    let dash_len = r.u32()? as usize;
    if dash_len > 64 {
        return Err(Error::Invalid(format!("dash array too long: {dash_len}")));
    }
    let mut dash = Vec::with_capacity(dash_len);
    for _ in 0..dash_len {
        let d = r.f64()?;
        if !d.is_finite() || d < 0.0 {
            return Err(Error::Invalid(format!("invalid dash value {d}")));
        }
        dash.push(d);
    }
    if !dash.is_empty() && !dash.iter().any(|&d| d > 0.0) {
        return Err(Error::Invalid(
            "dash array must include a positive length".to_owned(),
        ));
    }

    let title = r.maybe("tooltip flag", |r| r.text(MAX_TEXT, "tooltip"))?;
    if let Some(ref t) = title {
        add_chars(totals, t.len())?;
    }

    let meaning = match r.byte()? {
        meaning_tag::NONE => Meaning::None,
        meaning_tag::SHOWS => {
            let path = r.text(MAX_SELECT_PATH, "select path")?;
            if !is_select_path(&path) {
                return Err(Error::Invalid(format!("invalid select path `{path}`")));
            }
            add_chars(totals, path.len())?;
            Meaning::Shows(path)
        }
        meaning_tag::TIME => {
            let from_ns = r.i128()?;
            let to_ns = r.i128()?;
            if from_ns >= to_ns {
                return Err(Error::Invalid(format!(
                    "time axis must run forwards, not {from_ns}..{to_ns}"
                )));
            }
            Meaning::Time(from_ns, to_ns)
        }
        other => return Err(Error::Invalid(format!("unknown meaning tag {other}"))),
    };

    let shape_tag = r.byte()?;
    let body = match shape_tag {
        shape_tag::RECT => {
            let x = check_finite(r.f64()?, "rect x")?;
            let y = check_finite(r.f64()?, "rect y")?;
            let width = check_non_neg(r.f64()?, "rect width")?;
            let height = check_non_neg(r.f64()?, "rect height")?;
            let radius_raw = check_non_neg(r.f64()?, "rect radius")?;
            let radius = (radius_raw > 0.0).then_some(radius_raw);
            ShapeBody::Rect {
                x,
                y,
                width,
                height,
                radius,
            }
        }
        shape_tag::CIRCLE => ShapeBody::Circle {
            x: check_finite(r.f64()?, "circle x")?,
            y: check_finite(r.f64()?, "circle y")?,
            r: check_non_neg(r.f64()?, "circle radius")?,
        },
        shape_tag::LINE => ShapeBody::Line {
            x1: check_finite(r.f64()?, "line x1")?,
            y1: check_finite(r.f64()?, "line y1")?,
            x2: check_finite(r.f64()?, "line x2")?,
            y2: check_finite(r.f64()?, "line y2")?,
        },
        shape_tag::POLYLINE => {
            let points = read_points(r, 4, totals, "polyline")?;
            ShapeBody::Polyline { points }
        }
        shape_tag::POLYGON => {
            let points = read_points(r, 6, totals, "polygon")?;
            ShapeBody::Polygon { points }
        }
        shape_tag::PATH => {
            let d = r.text(MAX_PATH, "path data")?;
            if !is_path_data(&d) {
                return Err(Error::Invalid("invalid SVG path data".to_owned()));
            }
            add_chars(totals, d.len())?;
            ShapeBody::Path { d }
        }
        shape_tag::TEXT => {
            let x = check_finite(r.f64()?, "text x")?;
            let y = check_finite(r.f64()?, "text y")?;
            let text = r.text(MAX_TEXT, "text")?;
            add_chars(totals, text.len())?;
            let size_raw = check_non_neg(r.f64()?, "text size")?;
            let size = (size_raw > 0.0).then_some(size_raw);
            let weight_raw = r.u32()?;
            let weight = if weight_raw == 0 {
                None
            } else if (1..=1000).contains(&weight_raw) {
                u16::try_from(weight_raw).ok()
            } else {
                return Err(Error::Invalid(format!("invalid font weight {weight_raw}")));
            };
            let flags = r.byte()?;
            if (flags & !0x0f) != 0 {
                return Err(Error::Invalid(format!("invalid text flags {flags:#x}")));
            }
            let mono = (flags & 1) != 0;
            let anchor = match (flags >> 1) & 3 {
                0 => Anchor::Start,
                1 => Anchor::Middle,
                2 => Anchor::End,
                other => return Err(Error::Invalid(format!("invalid text anchor {other}"))),
            };
            let middle_baseline = (flags & 8) != 0;
            ShapeBody::Text {
                x,
                y,
                text,
                size,
                weight,
                mono,
                anchor,
                middle_baseline,
            }
        }
        shape_tag::GROUP => {
            let x = check_finite(r.f64()?, "group x")?;
            let y = check_finite(r.f64()?, "group y")?;
            let mut no_targets = None;
            let shapes = read_marks(
                r,
                depth + 1,
                drawing_width,
                row_count,
                totals,
                time_axis,
                &mut no_targets,
            )?;
            ShapeBody::Group { x, y, shapes }
        }
        shape_tag::IMAGE => {
            let x = check_finite(r.f64()?, "image x")?;
            let y = check_finite(r.f64()?, "image y")?;
            let width = check_non_neg(r.f64()?, "image width")?;
            let height = check_non_neg(r.f64()?, "image height")?;
            let columns = r.u32()?;
            let rows = r.u32()?;
            if columns == 0 || rows == 0 {
                return Err(Error::Invalid(
                    "image columns and rows must be at least 1".to_owned(),
                ));
            }
            let pixel_count = (columns as usize)
                .checked_mul(rows as usize)
                .ok_or_else(|| Error::Invalid("image dimensions overflow".to_owned()))?;
            totals.pixels = totals.pixels.saturating_add(pixel_count);
            if totals.pixels > MAX_PIXELS {
                return Err(Error::Invalid(format!(
                    "drawing exceeds {MAX_PIXELS} image pixels"
                )));
            }
            let expected_bytes = pixel_count
                .checked_mul(4)
                .ok_or_else(|| Error::Invalid("image byte count overflow".to_owned()))?;
            let smooth = r.flag("image smooth flag")?;
            let byte_len = r.u32()? as usize;
            if byte_len != expected_bytes {
                return Err(Error::Invalid(format!(
                    "image pixels are {byte_len} bytes, expected {expected_bytes} for {columns}x{rows}"
                )));
            }
            let pixels = r.take(byte_len)?.to_vec();
            ShapeBody::Image {
                x,
                y,
                width,
                height,
                columns,
                rows,
                smooth,
                pixels,
            }
        }
        other => return Err(Error::Invalid(format!("unknown shape tag {other}"))),
    };

    let mut select = None;
    match meaning {
        Meaning::Time(from_ns, to_ns) => {
            let ShapeBody::Rect { x, width, .. } = body else {
                return Err(Error::Invalid(
                    "shows_time is only valid on a rect mark".to_owned(),
                ));
            };
            if row_count.is_some() {
                *time_axis = Some(extrapolate_time_axis(
                    x,
                    width,
                    from_ns,
                    to_ns,
                    drawing_width,
                ));
            }
            return Ok(None);
        }
        Meaning::Shows(path) => {
            if let (
                Some(max_rows),
                Some(targets_vec),
                ShapeBody::Rect {
                    x,
                    y,
                    width,
                    height,
                    ..
                },
            ) = (row_count, targets.as_mut(), &body)
                && let Some(row) = parse_row_index(&path)
            {
                if row >= max_rows {
                    return Err(Error::Invalid(format!(
                        "mark references row {row}, past the {max_rows} rows"
                    )));
                }
                targets_vec.push(([*x, *y, *x + *width, *y + *height], row));
                if fill.is_none() && stroke.is_none() {
                    return Ok(None);
                }
            } else {
                select = Some(path);
            }
        }
        Meaning::None => {}
    }

    Ok(Some(Shape {
        body,
        fill,
        stroke,
        stroke_width,
        opacity,
        dash,
        title,
        select,
    }))
}

/// Converts a finite `f64` via truncation if it lies strictly within `i128::MIN..=i128::MAX`.
fn trunc_f64_to_i128(value: f64) -> Option<i128> {
    // `-2^127` (`i128::MIN`) is exact in `f64`; `i128::MAX` rounds up to `+2^127`,
    // so exclude values `>= 2^127` to avoid saturating out-of-range casts.
    const MIN_I128: f64 = -170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    const UPPER_EXCLUSIVE: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if !value.is_finite() {
        return None;
    }
    let truncated = value.trunc();
    if !(MIN_I128..UPPER_EXCLUSIVE).contains(&truncated) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "range-checked finite f64 fits within i128::MIN..=i128::MAX"
    )]
    Some(truncated as i128)
}

fn extrapolate_time_axis(
    x: f64,
    box_width: f64,
    from_ns: i128,
    to_ns: i128,
    drawing_width: f64,
) -> TimeAxis {
    if from_ns >= to_ns
        || (x == 0.0 && box_width.to_bits() == drawing_width.to_bits())
        || box_width <= 0.0
    {
        return TimeAxis { from_ns, to_ns };
    }
    #[expect(clippy::cast_precision_loss, reason = "time extrapolation matches JS")]
    let per_px = to_ns.abs_diff(from_ns) as f64 / box_width;
    let Some(left_delta) = trunc_f64_to_i128(x * per_px) else {
        return TimeAxis { from_ns, to_ns };
    };
    let Some(right_delta) = trunc_f64_to_i128((drawing_width - (x + box_width)) * per_px) else {
        return TimeAxis { from_ns, to_ns };
    };
    match (
        from_ns.checked_sub(left_delta),
        to_ns.checked_add(right_delta),
    ) {
        (Some(start), Some(end)) if start < end => TimeAxis {
            from_ns: start,
            to_ns: end,
        },
        _ => TimeAxis { from_ns, to_ns },
    }
}

fn parse_row_index(path: &str) -> Option<usize> {
    let rest = path.strip_prefix("rows[")?;
    let digits = rest.strip_suffix(']')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn build_bands(mut targets: Vec<([f64; 4], usize)>) -> Vec<Band> {
    targets.sort_by(|(a, _), (b, _)| a[1].total_cmp(&b[1]).then(a[0].total_cmp(&b[0])));
    let mut bands: Vec<Band> = Vec::new();
    for ([x0, y0, x1, y1], row) in targets {
        if bands.last().is_none_or(|b| b.top.to_bits() != y0.to_bits()) {
            bands.push(Band {
                top: y0,
                end: y1,
                spans: Vec::new(),
            });
        }
        if let Some(band) = bands.last_mut() {
            let left = band.spans.last().map_or(0.0_f64, |s| s.1).max(x0);
            if x1 > left {
                band.spans.push((left, x1, row));
            }
        }
    }
    bands.retain(|b| !b.spans.is_empty());
    bands
}

fn read_points(
    r: &mut Reader<'_>,
    min_coords: usize,
    totals: &mut Totals,
    what: &str,
) -> Result<Vec<f64>, Error> {
    let n = r.u32()? as usize;
    if n < min_coords || !n.is_multiple_of(2) {
        return Err(Error::Invalid(format!(
            "{what} must have an even count >= {min_coords} of coordinates, not {n}"
        )));
    }
    totals.points = totals.points.saturating_add(n);
    if totals.points > MAX_POINTS {
        return Err(Error::Invalid(format!(
            "drawing exceeds {MAX_POINTS} coordinates"
        )));
    }
    let mut points = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        points.push(check_finite(r.f64()?, what)?);
    }
    Ok(points)
}

fn add_chars(totals: &mut Totals, count: usize) -> Result<(), Error> {
    totals.characters = totals.characters.saturating_add(count);
    if totals.characters > MAX_CHARACTERS {
        return Err(Error::Invalid(format!(
            "drawing exceeds {MAX_CHARACTERS} characters"
        )));
    }
    Ok(())
}

fn check_finite(v: f64, what: &str) -> Result<f64, Error> {
    if !v.is_finite() {
        return Err(Error::Invalid(format!("{what} must be finite, not {v}")));
    }
    Ok(v)
}

fn check_non_neg(v: f64, what: &str) -> Result<f64, Error> {
    if !v.is_finite() || v < 0.0 {
        return Err(Error::Invalid(format!(
            "{what} must be finite and non-negative, not {v}"
        )));
    }
    Ok(v)
}

fn check_side(v: f64, what: &str) -> Result<f64, Error> {
    if !v.is_finite() || !(1.0..=MAX_SIDE).contains(&v) {
        return Err(Error::Invalid(format!(
            "{what} must be between 1 and {MAX_SIDE}, not {v}"
        )));
    }
    Ok(v)
}

/// Validates a selection path matching `web/src/visualize/visualization.ts::isSelect`.
#[must_use]
pub const fn is_select_path(path: &str) -> bool {
    if path.is_empty() || path.len() > MAX_SELECT_PATH {
        return false;
    }
    let bytes = path.as_bytes();
    let mut i = 0_usize;
    let mut first = true;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == start || i >= bytes.len() || bytes[i] != b']' {
                return false;
            }
            i += 1;
        } else {
            if !first {
                if bytes[i] != b'.' {
                    return false;
                }
                i += 1;
            }
            if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                return false;
            }
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
        }
        first = false;
    }
    true
}

/// Validates SVG path `d` grammar matching `web/src/visualize/visualization.ts::isPathData`.
#[must_use]
pub fn is_path_data(d: &str) -> bool {
    if d.len() > MAX_PATH {
        return false;
    }
    let bytes = d.as_bytes();
    let mut at = 0_usize;
    let mut command: Option<u8> = None;
    let mut count = 0_usize;

    let whole = |cmd: Option<u8>, count: usize| -> bool {
        let Some(cmd) = cmd else {
            return true;
        };
        let each = match cmd {
            b'm' | b'l' | b't' => 2,
            b'h' | b'v' => 1,
            b'c' => 6,
            b's' | b'q' => 4,
            b'a' => 7,
            b'z' => 0,
            _ => return false,
        };
        each == 0 || (count > 0 && count.is_multiple_of(each))
    };

    while at < bytes.len() {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if at >= bytes.len() {
            break;
        }
        if bytes[at] == b',' {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            if at >= bytes.len() {
                return false;
            }
        }
        let b = bytes[at];
        let lower = b.to_ascii_lowercase();
        if matches!(
            lower,
            b'm' | b'l' | b'h' | b'v' | b'c' | b's' | b'q' | b't' | b'a' | b'z'
        ) {
            if !whole(command, count) || (command.is_none() && lower != b'm') {
                return false;
            }
            command = Some(lower);
            count = 0;
            at += 1;
        } else if let Some(next) = scan_number(bytes, at) {
            if command.is_none() || command == Some(b'z') {
                return false;
            }
            count += 1;
            at = next;
        } else {
            return false;
        }
    }

    command.is_some() && whole(command, count)
}

const fn scan_number(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let has_int = i > digits_start;
    let has_frac = if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        i > frac_start
    } else {
        false
    };
    if !has_int && !has_frac {
        return None;
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let mut e = i + 1;
        if e < bytes.len() && matches!(bytes[e], b'+' | b'-') {
            e += 1;
        }
        let exp_start = e;
        while e < bytes.len() && bytes[e].is_ascii_digit() {
            e += 1;
        }
        if e > exp_start {
            i = e;
        }
    }
    Some(i)
}
