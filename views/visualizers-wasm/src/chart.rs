//! Shared layout, axis, legend, diff, and panel helpers for the built-in visualizers.

use microscope_visualizer::{
    Anchor, Circle, Color, Context, Drawing, Image, Line, Marks, Pixels, Rect, Result, Stroke,
    Text, Theme,
    text::{fixed, len, num, precise, round, truncate},
    ticks::{Axis, label, ten},
    time::edges,
    value::{Column, Value, exact},
};

/// Cartesian plot frame with outer canvas dimensions and inner plot margins.
pub struct ChartFrame {
    pub width: f64,
    pub height: f64,
    pub left: f64,
    pub right: f64,
    pub top: f64,
    pub bottom: f64,
}

impl ChartFrame {
    pub fn new(
        width: f64,
        height: f64,
        left: f64,
        right_margin: f64,
        top: f64,
        bottom_margin: f64,
    ) -> Self {
        Self {
            width,
            height,
            left,
            right: width - right_margin,
            top,
            bottom: height - bottom_margin,
        }
    }

    pub fn to_x(&self, axis: &Axis, v: f64) -> f64 {
        self.left + axis.place(v) * (self.right - self.left)
    }

    pub fn to_y(&self, axis: &Axis, v: f64) -> f64 {
        self.bottom - axis.place(v) * (self.bottom - self.top)
    }

    pub fn draw_y_grid(
        &self,
        marks: &mut Marks,
        theme: &Theme,
        ticks: &[f64],
        to_y: impl Fn(f64) -> f64,
    ) {
        for &tick in ticks {
            let y = to_y(tick);
            marks.add(
                Line::new([self.left, y], [self.right, y]).stroke(if tick == 0.0 {
                    theme.ink3
                } else {
                    theme.line
                }),
            );
            marks.add(
                Text::new([self.left - 6.0, y], label(tick))
                    .size(11.0)
                    .anchor(Anchor::Right)
                    .fill(theme.ink3),
            );
        }
    }

    pub fn draw_x_ticks(
        &self,
        marks: &mut Marks,
        theme: &Theme,
        ticks: &[f64],
        to_x: impl Fn(f64) -> f64,
        grid_lines: bool,
        label_y: f64,
    ) {
        for &tick in ticks {
            let x = to_x(tick);
            if grid_lines {
                marks.add(
                    Line::new([x, self.top], [x, self.bottom]).stroke(if tick == 0.0 {
                        theme.ink3
                    } else {
                        theme.line
                    }),
                );
            }
            marks.add(
                Text::new([x, label_y], label(tick))
                    .size(11.0)
                    .anchor(Anchor::BaselineCenter)
                    .fill(theme.ink3),
            );
        }
    }

    pub fn finish(&self, marks: Marks, caption: Vec<String>) -> Drawing {
        Drawing {
            width: (self.width as u32).max(1),
            height: (self.height.ceil() as u32).max(1),
            caption: Some(caption.join(", ")),
            marks,
        }
    }
}

pub fn clamped_width(ctx: &Context<'_>) -> f64 {
    f64::from(ctx.width.clamp(320, 1600))
}

pub fn host_width(ctx: &Context<'_>, max: f64) -> f64 {
    round(ctx.host().width.clamp(320.0, max))
}

pub fn line_legend<'a>(
    marks: &mut Marks,
    theme: &Theme,
    mut x: f64,
    y: f64,
    items: impl IntoIterator<Item = (&'a str, Color)>,
) {
    for (name, color) in items {
        marks.add(Line::new([x, y], [x + 12.0, y]).stroke(Stroke::new(color).width(2.0)));
        marks.add(
            Text::new([x + 16.0, y], name)
                .anchor(Anchor::Left)
                .size(11.0)
                .fill(theme.ink2),
        );
        x += 28.0 + len(name) as f64 * 6.5;
    }
}

pub fn dot_legend<'a>(
    marks: &mut Marks,
    theme: &Theme,
    mut x: f64,
    y: f64,
    items: impl IntoIterator<Item = (&'a str, Color)>,
) {
    for (name, color) in items {
        marks.add(Circle::new([x + 4.0, y], 4.0).fill(color));
        marks.add(
            Text::new([x + 12.0, y], name)
                .anchor(Anchor::Left)
                .size(11.0)
                .fill(theme.ink2),
        );
        x += 26.0 + len(name) as f64 * 6.5;
    }
}

/// Pushes vertically-sorted label positions apart so neighbors stay at least `min_gap` px apart.
pub fn spread_y<T>(
    items: &mut [T],
    y_of: impl Fn(&T) -> f64,
    set_y: impl Fn(&mut T, f64),
    min_gap: f64,
) {
    items.sort_by(|a, b| y_of(a).total_cmp(&y_of(b)));
    for k in 1..items.len() {
        let floor = y_of(&items[k - 1]) + min_gap;
        let next = y_of(&items[k]).max(floor);
        set_y(&mut items[k], next);
    }
}

pub fn previous<'a, T>(
    ctx: &Context<'a>,
    parse: impl FnOnce(&Value<'a>) -> Result<T>,
) -> Option<T> {
    ctx.previous.as_ref().and_then(|old| parse(&old.raw()).ok())
}

pub fn finite_bounds(values: impl Iterator<Item = f64>) -> Option<(f64, f64)> {
    let (lo, hi) = values
        .filter(|v| v.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (if v < lo { v } else { lo }, if v > hi { v } else { hi })
        });
    (lo <= hi).then_some((lo, hi))
}

pub fn or_one(v: f64) -> f64 {
    if v == 0.0 { 1.0 } else { v }
}

pub fn say(v: f64) -> String {
    exact(&Value::Null, 0, v)
}

/// Exact text, cut to six digits once it runs long.
pub fn brief(v: f64) -> String {
    shorten(say(v))
}

pub fn shorten(text: String) -> String {
    let long = text.contains('e')
        || text
            .split_once('.')
            .is_some_and(|(_, part)| part.len() >= 7);
    match text.parse::<f64>() {
        Ok(v) if long && v.is_finite() => num(precise(v, 6)),
        _ => text,
    }
}

pub fn plural(n: usize, singular: &str, plural: &str) -> String {
    format!("{n} {}", if n == 1 { singular } else { plural })
}

pub fn item_name(item: &Value<'_>) -> String {
    item.str("name").map_or_else(|| item.text(), str::to_owned)
}

pub fn diff_caption(changes: usize, singular: &str, plural_noun: &str, suffix: &str) -> String {
    if changes == 0 {
        "unchanged since the stop before".to_owned()
    } else if singular.is_empty() {
        format!("{changes} changed since the stop before{suffix}")
    } else {
        format!(
            "{} changed since the stop before{suffix}",
            plural(changes, singular, plural_noun)
        )
    }
}

pub fn log_ticks(lo: f64, hi: f64) -> Axis {
    let (start, end) = (ten(lo.log10().floor()), ten(hi.log10().ceil()));
    // Past a double's range either way, there are no powers of ten to count through.
    let bounded = start > 0.0 && end.is_finite();
    let ticks = std::iter::successors(bounded.then_some(start), |t| Some(t * 10.0))
        .take_while(|t| *t <= end * 1.0001)
        .collect();
    Axis {
        lo: start,
        hi: if end == start { start * 10.0 } else { end },
        ticks,
    }
}

pub fn log_count_ticks(most: f64) -> Axis {
    let mut ticks = vec![1.0];
    while ticks[ticks.len() - 1] < most {
        ticks.push(ticks[ticks.len() - 1] * 10.0);
    }
    Axis {
        lo: 1.0,
        hi: ticks[ticks.len() - 1].max(10.0),
        ticks,
    }
}

pub fn palette_color(theme: &Theme, idx: usize) -> Color {
    let palette = theme.series_palette();
    if palette.is_empty() {
        theme.accent
    } else {
        palette[idx % palette.len()]
    }
}

pub fn delta_color(theme: &Theme, delta: f64) -> Color {
    if delta > 0.0 {
        theme.bad
    } else if delta < 0.0 {
        theme.good
    } else {
        theme.ink2
    }
}

pub fn percent_1dp(part: f64, whole: f64) -> String {
    if whole == 0.0 {
        return "—".to_owned();
    }
    match part / whole * 100.0 {
        p if p > 0.0 && p < 0.1 => "<0.1%".to_owned(),
        p if p > 99.9 && p < 100.0 => ">99.9%".to_owned(),
        p => format!("{}%", num(fixed(p, 1).parse().unwrap_or(p))),
    }
}

pub fn unit<'a>(raw: &'a Value<'a>, name: &str) -> &'a str {
    raw.get("units")
        .and_then(|units| units.str(name))
        .unwrap_or("")
}

pub fn col_num(col: Option<&Column<'_>>, i: usize) -> Option<f64> {
    col.and_then(|c| c.data.f64_at(i))
}

pub fn check_uniform_rows<T>(rows: &[Vec<T>]) -> Result<usize> {
    let width = rows[0].len();
    if let Some((r, row)) = rows.iter().enumerate().find(|(_, row)| row.len() != width) {
        return Err(format!(
            "row {r} holds {}, and row 0 holds {width}",
            row.len()
        ));
    }
    Ok(width)
}

pub fn mask_image(over: Rect, columns: usize, mask: &[bool], rgba: [u8; 4]) -> Image {
    let pixels: Vec<u8> = mask
        .iter()
        .flat_map(|&m| if m { rgba } else { [0; 4] })
        .collect();
    Image::new(over, &Pixels::rgba(columns, pixels))
}

#[derive(Clone, Copy)]
pub struct LabelStyle {
    pub fill: Color,
    pub size: f64,
    pub weight: u16,
    pub anchor: Anchor,
}

impl LabelStyle {
    pub fn new(fill: Color, size: f64, anchor: Anchor) -> Self {
        Self {
            fill,
            size,
            weight: 0,
            anchor,
        }
    }
}

/// Shared drawing surface for dashboard panels (`series`, `events`, `profile`, `summary`, `latency_budget`).
pub struct Panel {
    pub size: (u32, u32),
    pub width: f64,
    pub height: f64,
    pub marks: Marks,
}

impl Panel {
    pub fn new(ctx: &Context<'_>, raw: &Value<'_>) -> Result<Self> {
        let size = (
            ctx.width,
            raw.num("height").ok_or("no height")?.round() as u32,
        );
        Ok(Self {
            size,
            width: f64::from(size.0),
            height: f64::from(size.1),
            marks: Marks::new(),
        })
    }

    pub fn rect(&mut self, x: f64, y: f64, w: f64, h: f64, fill: Color, opacity: f64) {
        if w > 0.0 && h > 0.0 {
            self.marks
                .add(Rect::new(x..x + w, y..y + h).fill(fill).opacity(opacity));
        }
    }

    pub fn rounded_rect(&mut self, [x, y, w, h]: [f64; 4], fill: Color, opacity: f64, radius: f64) {
        if w > 0.0 && h >= 0.0 {
            self.marks.add(
                Rect::new(x..x + w, y..y + h)
                    .rounded(radius)
                    .fill(fill)
                    .opacity(opacity),
            );
        }
    }

    pub fn mono(&mut self, pos: [f64; 2], text: &str, size: f64, anchor: Anchor, fill: Color) {
        if !text.is_empty() {
            self.marks.add(
                Text::new(pos, text)
                    .mono()
                    .size(size)
                    .anchor(anchor)
                    .fill(fill),
            );
        }
    }

    pub fn clipped(
        &mut self,
        pos: [f64; 2],
        text: &str,
        room: f64,
        char_ratio: f64,
        style: LabelStyle,
    ) {
        let limit = (room / (style.size * char_ratio)).floor().min(1024.0);
        if limit < 1.0 {
            return;
        }
        let mut mark = Text::new(pos, truncate(text, limit as usize))
            .mono()
            .size(style.size)
            .anchor(style.anchor)
            .fill(style.fill);
        if style.weight != 0 {
            mark = mark.weight(style.weight);
        }
        self.marks.add(mark);
    }

    pub fn row_hit(&mut self, y: f64, h: f64, left: f64, right: f64, row: usize) {
        let (top, end) = (y.max(0.0), (y + h).min(self.height));
        if right > left && end > top {
            self.marks
                .add(Rect::new(left..right, top..end).shows_path(Some(format_row_path(row))));
        }
    }

    pub fn tree_branch(&mut self, x: f64, y: f64, v_len: f64, h_len: f64, fill: Color) {
        self.rect(x, y, 1.0, v_len, fill, 0.65);
        self.rect(x, y + v_len, h_len, 1.0, fill, 0.65);
    }

    pub fn shows_time(
        &mut self,
        first: &Value<'_>,
        x0: f64,
        duration: f64,
        unit: &str,
    ) -> (i128, i128) {
        let (from, to) = edges(first, x0, duration, unit);
        if to > from {
            self.marks
                .add(Rect::new(0.0..self.width, 0.0..self.height).shows_time(from..to));
        }
        (from, to)
    }

    pub fn finish(self, caption: impl Into<String>) -> Drawing {
        Drawing {
            width: self.size.0,
            height: self.size.1,
            caption: Some(caption.into()),
            marks: self.marks,
        }
    }
}

/// Fast `rows[<n>]` formatter avoiding `core::fmt` overhead inside `wasmi`.
fn format_row_path(mut row: usize) -> String {
    let mut digits = [0u8; 20];
    let mut len = 0usize;
    if row == 0 {
        digits[0] = b'0';
        len = 1;
    } else {
        while row > 0 {
            digits[len] = b'0' + (row % 10) as u8;
            row /= 10;
            len += 1;
        }
    }
    let mut out = String::with_capacity(6 + len);
    out.push_str("rows[");
    for i in (0..len).rev() {
        out.push(digits[i] as char);
    }
    out.push(']');
    out
}
