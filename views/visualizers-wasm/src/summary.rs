//! Stat, table, ranked and breakdown panels.

use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Input, Marks, Rect, Result, Text,
    text::{
        clip, commas, duration_scale_ns, fixed, format_unit_value, is_bytes_unit, len, num,
        truncate,
    },
    time::{digits, iso},
    value::Value,
};

struct Panel {
    width: f64,
    height: f64,
    marks: Marks,
}

impl Panel {
    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64, fill: Color, opacity: f64) {
        if w > 0.0 && h > 0.0 {
            self.marks
                .add(Rect::new(x..x + w, y..y + h).fill(fill).opacity(opacity));
        }
    }

    /// Text on one line, cut to the room it has.
    fn text(
        &mut self,
        [x, y]: [f64; 2],
        label: &str,
        room: f64,
        anchor: Anchor,
        fill: Color,
        size: f64,
    ) {
        let count = (room / (size * 0.64)).floor().min(1024.0);
        if count < 1.0 {
            return;
        }
        self.marks.add(
            Text::new([x, y], truncate(&one_line(label), count as usize))
                .mono()
                .size(size)
                .anchor(anchor)
                .fill(fill),
        );
    }

    fn hit(&mut self, y: f64, h: f64, row: usize) {
        let (top, end) = (y.max(0.0), (y + h).min(self.height));
        if self.width > 0.0 && end > top {
            self.marks
                .add(Rect::new(0.0..self.width, top..end).shows_path(Some(format!("rows[{row}]"))));
        }
    }
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let size = (
        ctx.width,
        raw.num("height").ok_or("no height")?.round() as u32,
    );
    let (width, height) = (f64::from(size.0), f64::from(size.1));
    let rows = raw.get("rows").and_then(Value::items).unwrap_or_default();
    let count = raw.num("rowCount").unwrap_or(0.0);
    let unit = raw
        .get("units")
        .and_then(|units| units.str("value"))
        .unwrap_or("");
    let (step, top) = (
        raw.num("step").unwrap_or(24.0),
        raw.num("top").unwrap_or(0.0),
    );
    let format = |value: &Value<'_>, unit: &str| amount(value, unit, ctx);
    let mut p = Panel {
        width,
        height,
        marks: Marks::new(),
    };

    let caption = match raw.str("projection").unwrap_or("") {
        _ if count == 0.0 => {
            p.text(
                [4.0, height / 2.0],
                "No data",
                width - 8.0,
                Anchor::Left,
                theme.ink,
                12.0,
            );
            "No data".to_owned()
        }
        "stat" => {
            let known = rows.first().and_then(|row| row.get("value")).is_some();
            let exact = raw.get("exact").unwrap_or(&Value::Null);
            let display = if known {
                format(exact, unit)
            } else {
                "No value".to_owned()
            };
            let size = ((width - 12.0) / (0.64 * len(&display) as f64))
                .max(11.0)
                .min(height * 0.42)
                .min(52.0);
            let mid = height / 2.0;
            p.text(
                [5.0, mid],
                &display,
                width - 8.0,
                Anchor::Left,
                if known { theme.ink } else { theme.ink2 },
                size,
            );
            let label = raw.str("valueLabel");
            if let Some(label) = label.filter(|label| !label.is_empty() && height >= 76.0) {
                p.text(
                    [6.0, mid - size / 2.0 - 12.0],
                    label,
                    width - 12.0,
                    Anchor::Left,
                    theme.ink2,
                    11.0,
                );
            }
            if !rows.is_empty() {
                p.hit(0.0, height, 0);
            }
            if known {
                format!("{}: {} {unit}", label.unwrap_or("undefined"), exact.text())
                    .trim()
                    .to_owned()
            } else {
                "No value".to_owned()
            }
        }
        "table" => {
            let columns = raw
                .get("columns")
                .and_then(Value::items)
                .unwrap_or_default();
            let types = raw.get("types").and_then(Value::items).unwrap_or_default();
            let shown = columns
                .len()
                .min(((width / 78.0).floor() as usize).max(1))
                .min(24);
            let column = width / shown.max(1) as f64;
            let size = if width < 320.0 { 10.0 } else { 12.0 };
            let kind = |j: usize| types.get(j).and_then(Value::as_str).unwrap_or("");
            let numeric =
                |j: usize| !matches!(kind(j), "string" | "timestamp" | "bool" | "boolean");
            let cell = |p: &mut Panel, j: usize, y: f64, label: &str, color: Color| {
                let (inset, anchor) = if numeric(j) {
                    (column - 5.0, Anchor::Right)
                } else {
                    (5.0, Anchor::Left)
                };
                p.text(
                    [column * j as f64 + inset, y],
                    label,
                    column - 10.0,
                    anchor,
                    color,
                    size,
                );
            };
            if top > 0.0 {
                p.rect(0.0, 0.0, width, top, theme.accent, 0.09);
                for (j, name) in columns.iter().enumerate().take(shown) {
                    cell(&mut p, j, top - step / 2.0, &name.text(), theme.ink2);
                }
            }
            for (i, row) in rows.iter().enumerate() {
                let y = top + i as f64 * step;
                p.rect(0.0, y + step - 1.0, width, 1.0, theme.line, 0.7);
                let cells = row.get("cells").and_then(Value::items).unwrap_or_default();
                for j in 0..shown {
                    let value = cells.get(j).unwrap_or(&Value::Null);
                    let label = match kind(j) {
                        "duration" => format(value, "ns"),
                        "timestamp" => format(value, "timestamp"),
                        _ if numeric(j) => format(value, ""),
                        _ => shown_text(value),
                    };
                    cell(
                        &mut p,
                        j,
                        y + step / 2.0,
                        &label,
                        if matches!(value, Value::Null) {
                            theme.ink2
                        } else {
                            theme.ink
                        },
                    );
                }
                p.hit(y, step, i);
            }
            let extra = columns.len() - shown;
            format!(
                "{} rows, {} columns{}",
                num(count),
                columns.len(),
                if extra > 0 {
                    format!(", {extra} more on hover")
                } else {
                    String::new()
                }
            )
        }
        projection => {
            let [minimum, maximum, sum, first] =
                ["minimum", "maximum", "sum", "first"].map(|name| raw.num(name).unwrap_or(0.0));
            let share = projection == "breakdown";
            let series = theme.series_palette();
            let tiny = width < 320.0;
            let size = if tiny { 10.0 } else { 12.0 };
            let label_width = (width * if tiny { 0.43 } else { 0.35 }).floor();
            let value_width = f64::min(width * 0.32, if share && !tiny { 155.0 } else { 105.0 });
            let track = width - label_width - value_width;
            let range = if maximum - minimum == 0.0 {
                1.0
            } else {
                maximum - minimum
            };
            let zero = if share {
                label_width
            } else {
                label_width - track * (minimum / range)
            };
            for (i, row) in rows.iter().enumerate() {
                let y = top + i as f64 * step;
                let mid = y + step / 2.0;
                let value = row.num("value");
                let part = value.filter(|_| sum > 0.0).map(|value| value / sum);
                p.text(
                    [2.0, mid],
                    &row.get("label").map_or_else(|| "—".to_owned(), Value::text),
                    label_width - 8.0,
                    Anchor::Left,
                    theme.ink,
                    size,
                );
                if share {
                    p.rect(label_width, mid - 4.0, track, 8.0, theme.line, 0.7);
                } else {
                    p.rect(zero, y + 2.0, 1.0, step - 4.0, theme.ink2, 0.6);
                }
                if let Some(value) = value {
                    let color = if share {
                        if series.is_empty() {
                            theme.accent
                        } else {
                            series[(first as usize + i) % series.len()]
                        }
                    } else if value < 0.0 {
                        theme.changed
                    } else {
                        theme.accent
                    };
                    let w = track
                        * if share {
                            part.unwrap_or(0.0)
                        } else {
                            value / range
                        };
                    let half = if share { 4.0 } else { 6.0 };
                    p.rect(
                        zero + w.min(0.0),
                        mid - half,
                        w.abs(),
                        half * 2.0,
                        color,
                        0.9,
                    );
                }
                let amount = format(row.get("value").unwrap_or(&Value::Null), unit);
                if share {
                    let percent = match part {
                        None => "—".to_owned(),
                        Some(part) if part > 0.0 && part < 0.001 => "<0.1%".to_owned(),
                        Some(part) => {
                            format!("{}%", num(fixed(100.0 * part, 1).parse().unwrap_or(0.0)))
                        }
                    };
                    p.text(
                        [width - 2.0, mid],
                        &percent,
                        value_width - 6.0,
                        Anchor::Right,
                        theme.ink,
                        size,
                    );
                    if value_width >= 124.0 {
                        p.text(
                            [width - 67.0, mid],
                            &amount,
                            value_width - 72.0,
                            Anchor::Right,
                            theme.ink2,
                            11.0,
                        );
                    }
                } else {
                    p.text(
                        [width - 2.0, mid],
                        &amount,
                        value_width - 6.0,
                        Anchor::Right,
                        theme.ink,
                        size,
                    );
                }
                p.hit(y, step, i);
            }
            if share {
                format!(
                    "{} total, {} groups",
                    format(&Value::Num(sum), unit),
                    num(count)
                )
            } else {
                format!("{} groups, highest first", num(count))
            }
        }
    };
    Ok(Drawing {
        width: size.0,
        height: size.1,
        caption: Some(clip(&caption, 512).to_owned()),
        marks: p.marks,
    })
}

fn shown_text(value: &Value<'_>) -> String {
    if matches!(value, Value::Null) {
        "—".to_owned()
    } else {
        value.text()
    }
}

/// Runs of white space become one space.
fn one_line(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let c = if c.is_whitespace() || c == '\u{feff}' {
            ' '
        } else {
            c
        };
        if c != ' ' || !out.ends_with(' ') {
            out.push(c);
        }
    }
    out
}

fn amount(value: &Value<'_>, unit: &str, ctx: &Context<'_>) -> String {
    let text = value.text();
    if matches!(value, Value::Null) {
        return "—".to_owned();
    }
    if unit == "timestamp"
        && let Some(ns) = digits(&text)
    {
        return iso(ctx.zones().wall(ns) / 1_000_000)[11..19].to_owned();
    }
    if let Some(formatted) = value.number().and_then(|n| format_unit_value(n, unit)) {
        return formatted;
    }
    if duration_scale_ns(unit).is_some() || is_bytes_unit(unit) {
        return format_unit_value(f64::NAN, unit).unwrap_or_else(|| "—".to_owned());
    }
    let whole = text.strip_prefix('-').unwrap_or(&text);
    let grouped = if (4..=24).contains(&whole.len()) && whole.bytes().all(|b| b.is_ascii_digit()) {
        commas(&text)
    } else {
        text
    };
    if unit.is_empty() {
        grouped
    } else {
        format!("{grouped} {unit}")
    }
}
