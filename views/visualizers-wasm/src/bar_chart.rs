use std::collections::BTreeMap;

use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Input, Line, Marks, Rect, Result, Stroke, Text,
    text::{descending, fits, len, num, round, truncate},
    ticks::{Axis, label, nice},
    value::{Total, Value, entries, name_of},
};

const MOST: usize = 40;
const MOST_IN_ORDER: usize = 400;

struct Bar<'a> {
    label: String,
    value: f64,
    raw: Value<'a>,
    index: usize,
    select: Option<String>,
}

impl Bar<'_> {
    fn text(&self) -> String {
        self.raw.exact()
    }
    fn key(&self, keyed: bool) -> String {
        if keyed {
            self.label.clone()
        } else {
            self.index.to_string()
        }
    }
}

struct Rest {
    count: usize,
    total: Total,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let raw = input.raw();
    let (bars, keyed) = bars_of(
        &raw,
        ctx.host().path(if raw.get("entries").is_some() {
            "entries"
        } else {
            "values"
        }),
    )?;
    let before: BTreeMap<String, f64> = ctx
        .previous
        .as_ref()
        .and_then(|old| bars_of(&old.raw(), None).ok())
        .map(|(bars, _)| bars.iter().map(|bar| (bar.key(keyed), bar.value)).collect())
        .unwrap_or_default();

    let order = raw
        .choice("sort", &["value", "label", "none"])?
        .unwrap_or(if keyed { "value" } else { "none" });
    let mut sorted: Vec<&Bar<'_>> = bars.iter().collect();
    match order {
        "value" => {
            sorted.sort_by(|a, b| descending(a.value, b.value).then_with(|| a.label.cmp(&b.label)))
        }
        "label" => sorted.sort_by(|a, b| a.label.cmp(&b.label)),
        _ => {}
    }

    // A long ranking folds its tail into one bar. A long sequence is cut.
    let (mut other, mut cut) = (None, 0);
    if order == "value" && sorted.len() > MOST {
        let rest = sorted.split_off(MOST);
        other = Some(Rest {
            count: rest.len(),
            total: Total::of(rest.iter().map(|bar| &bar.raw)),
        });
    } else if sorted.len() > MOST_IN_ORDER {
        cut = sorted.len() - MOST_IN_ORDER;
        sorted.truncate(MOST_IN_ORDER);
    }

    let known = || {
        sorted
            .iter()
            .map(|bar| bar.value)
            .chain(before.values().copied())
            .filter(|v| v.is_finite())
    };
    let lo = known().fold(0.0, f64::min);
    let mut hi = known().fold(0.0, f64::max);
    if let Some(other) = &other {
        hi = f64::max(hi, other.total.number());
    }
    if lo == hi {
        hi = 1.0;
    }

    let chart = Chart {
        axis: nice(lo, hi),
        width: round(ctx.host().width.clamp(320.0, 1600.0)),
        before,
        keyed,
        shown: &sorted,
        other: other.as_ref(),
        ctx,
    };
    let vertical = raw.choice("orientation", &["horizontal", "vertical"])? == Some("vertical");
    let mut d = if vertical {
        chart.vertical()
    } else {
        chart.horizontal()
    };

    let mut caption = vec![
        format!(
            "{} {}",
            bars.len(),
            if bars.len() == 1 { "entry" } else { "entries" }
        ),
        format!("total {}", Total::of(bars.iter().map(|bar| &bar.raw))),
    ];
    if let Some(most) = largest(bars.iter()) {
        caption.push(format!("max {} at {}", most.text(), most.label));
    }
    let negative = bars.iter().filter(|bar| bar.value < 0.0).count();
    if negative > 0 {
        caption.push(format!("{negative} negative"));
    }
    let odd = bars.iter().filter(|bar| !bar.value.is_finite()).count();
    if odd > 0 {
        caption.push(format!("{odd} NaN or ±∞ (drawn as nothing)"));
    }
    caption.push(
        match (order, keyed) {
            ("value", true) => "sorted by value (a map's order may be random)",
            ("value", false) => "sorted by value",
            ("label", _) => "sorted by label",
            _ => "in the program's order",
        }
        .to_owned(),
    );
    if let Some(other) = &other {
        caption.push(format!(
            "top {MOST} + Other ({} more, total {})",
            other.count, other.total
        ));
    }
    if cut > 0 {
        caption.push(format!(
            "the first {MOST_IN_ORDER}; {cut} more in the Table"
        ));
    }
    if !chart.before.is_empty() {
        caption.push("| = the stop before".to_owned());
    }
    d.caption = Some(caption.join(", "));
    Ok(d)
}

fn largest<'b, 'a: 'b>(bars: impl Iterator<Item = &'b Bar<'a>>) -> Option<&'b Bar<'a>> {
    bars.filter(|bar| bar.value.is_finite())
        .reduce(|best, bar| if bar.value > best.value { bar } else { best })
}

struct Chart<'c, 'a> {
    axis: Axis,
    width: f64,
    keyed: bool,
    before: BTreeMap<String, f64>,
    shown: &'c [&'c Bar<'a>],
    other: Option<&'c Rest>,
    ctx: &'c Context<'a>,
}

/// One bar as drawn: a program's, or the fold of the rest.
struct Item {
    label: String,
    value: f64,
    text: String,
    was: Option<f64>,
    fill: Color,
    title: String,
    select: Option<String>,
}

impl Chart<'_, '_> {
    fn items(&self) -> Vec<Item> {
        let theme = &self.ctx.theme;
        let mut items: Vec<Item> = self
            .shown
            .iter()
            .map(|bar| Item {
                label: bar.label.clone(),
                value: bar.value,
                text: bar.text(),
                fill: theme.series(0),
                select: bar.select.clone(),
                was: self
                    .before
                    .get(&bar.key(self.keyed))
                    .copied()
                    .filter(|was| was.is_finite() && *was != bar.value),
                title: format!("{}: {}", bar.label, bar.text()),
            })
            .collect();
        if let Some(Rest { count, total }) = self.other {
            items.push(Item {
                label: format!("Other ({count} more)"),
                value: total.number(),
                text: total.to_string(),
                was: None,
                fill: theme.ink3,
                select: None,
                title: format!("Other: {count} more entries, total {total}"),
            });
        }
        items
    }

    fn horizontal(&self) -> Drawing {
        const ROW: f64 = 22.0;
        let theme = &self.ctx.theme;
        let items = self.items();
        let label_width = self
            .shown
            .iter()
            .map(|bar| len(&bar.label) as f64 * 6.4 + 8.0)
            .fold(48.0, f64::max)
            .min(180.0);
        let (left, right) = (label_width + 8.0, self.width - 72.0);
        let height = 30.0 + items.len() as f64 * ROW;
        let to_x = |v: f64| left + self.axis.place(v) * (right - left);

        let mut marks = Marks::new();
        for &tick in &self.axis.ticks {
            marks.add(
                Line::new([to_x(tick), 4.0], [to_x(tick), height - 22.0]).stroke(if tick == 0.0 {
                    theme.ink3
                } else {
                    theme.line
                }),
            );
            marks.add(
                Text::new([to_x(tick), height - 8.0], label(tick))
                    .size(11.0)
                    .anchor(Anchor::BaselineCenter)
                    .fill(theme.ink3),
            );
        }

        let zero = to_x(0.0);
        for (k, bar) in items.into_iter().enumerate() {
            let y = 8.0 + k as f64 * ROW;
            let end = if bar.value.is_finite() {
                to_x(bar.value)
            } else {
                zero
            };
            let x0 = zero.min(end);
            let w = (end - zero).abs().max(1.0);
            marks.add(
                Rect::new(x0..x0 + w, y..y + 14.0)
                    .rounded(2.0)
                    .fill(bar.fill)
                    .tooltip(bar.title)
                    .shows_path(bar.select),
            );
            marks.add(
                Text::new(
                    [left - 8.0, y + 7.0],
                    truncate(&bar.label, fits(label_width, 6.4)),
                )
                .size(11.0)
                .anchor(Anchor::Right)
                .fill(theme.ink2)
                .tooltip(bar.label.clone()),
            );
            let (x, anchor) = if bar.value < 0.0 {
                (zero.min(end) - 5.0, Anchor::Right)
            } else {
                (zero.max(end) + 5.0, Anchor::Left)
            };
            marks.add(
                Text::new([x, y + 7.0], bar.text)
                    .size(11.0)
                    .mono()
                    .anchor(anchor)
                    .fill(theme.ink),
            );
            if let Some(was) = bar.was {
                marks.add(
                    Line::new([to_x(was), y - 2.0], [to_x(was), y + 16.0])
                        .stroke(Stroke::new(theme.ink).width(1.5))
                        .tooltip(format!("{} at the stop before: {}", bar.label, num(was))),
                );
            }
        }
        Drawing {
            width: (self.width as u32).max(1),
            height: (height.ceil() as u32).max(1),
            caption: None,
            marks,
        }
    }

    fn vertical(&self) -> Drawing {
        let theme = &self.ctx.theme;
        let mut items = self.items();
        if self.other.is_some()
            && let Some(last) = items.last_mut()
        {
            last.label = "Other".to_owned();
        }
        let (left, right, top, bottom) = (56.0, self.width - 12.0, 18.0, 236.0);
        let rows = items.len() as f64;
        let slot = (right - left) / rows.max(1.0);
        let thickness = (slot - 2.0).clamp(1.0, 24.0);
        let to_y = |v: f64| bottom - self.axis.place(v) * (bottom - top);

        let mut marks = Marks::new();
        for &tick in &self.axis.ticks {
            marks.add(
                Line::new([left, to_y(tick)], [right, to_y(tick)]).stroke(if tick == 0.0 {
                    theme.ink3
                } else {
                    theme.line
                }),
            );
            marks.add(
                Text::new([left - 6.0, to_y(tick)], label(tick))
                    .size(11.0)
                    .anchor(Anchor::Right)
                    .fill(theme.ink3),
            );
        }

        let every = (rows / ((right - left) / 44.0).floor().max(1.0))
            .ceil()
            .max(1.0);
        let zero = to_y(0.0);
        for (k, bar) in items.into_iter().enumerate() {
            let x = left + k as f64 * slot + (slot - thickness) / 2.0;
            let end = if bar.value.is_finite() {
                to_y(bar.value)
            } else {
                zero
            };
            let y0 = zero.min(end);
            let h = (end - zero).abs().max(1.0);
            marks.add(
                Rect::new(x..x + thickness, y0..y0 + h)
                    .rounded((thickness / 2.0).min(2.0))
                    .fill(bar.fill)
                    .tooltip(bar.title)
                    .shows_path(bar.select),
            );
            if k as f64 % every == 0.0 {
                marks.add(
                    Text::new(
                        [x + thickness / 2.0, bottom + 14.0],
                        truncate(&bar.label, fits(slot * every, 6.4)),
                    )
                    .size(11.0)
                    .anchor(Anchor::BaselineCenter)
                    .fill(theme.ink3)
                    .tooltip(bar.label.clone()),
                );
            }
            if let Some(was) = bar.was {
                marks.add(
                    Line::new([x - 2.0, to_y(was)], [x + thickness + 2.0, to_y(was)])
                        .stroke(Stroke::new(theme.ink).width(1.5))
                        .tooltip(format!("{} at the stop before: {}", bar.label, num(was))),
                );
            }
        }

        if let Some(most) = largest(self.shown.iter().copied()).filter(|bar| bar.value > 0.0) {
            let k = self
                .shown
                .iter()
                .position(|bar| bar.index == most.index)
                .unwrap_or(0) as f64;
            marks.add(
                Text::new(
                    [left + k * slot + slot / 2.0, to_y(most.value) - 5.0],
                    most.text(),
                )
                .size(11.0)
                .mono()
                .anchor(Anchor::BaselineCenter)
                .fill(theme.ink),
            );
        }
        Drawing {
            width: (self.width as u32).max(1),
            height: 262,
            caption: None,
            marks,
        }
    }
}

fn bars_of<'a>(input: &Value<'a>, path: Option<&str>) -> Result<(Vec<Bar<'a>>, bool)> {
    let source = input
        .get("entries")
        .or_else(|| input.get("values"))
        .ok_or("bar-chart takes `values`, or `entries`: labels and their numbers")?;
    let named = if input.get("entries").is_some() {
        "entries"
    } else {
        "values"
    };
    let bar =
        |label: String, raw: Value<'a>, index: usize, what: &str, select: Option<String>| match raw
            .number()
        {
            Some(value) => Ok(Bar {
                label,
                value,
                raw,
                index,
                select,
            }),
            None => Err(format!(
                "bar-chart draws numbers, and `{what}[{index}]` is {}",
                raw.kind()
            )),
        };

    if let Some(pairs) = entries(source) {
        let bars = pairs
            .into_iter()
            .enumerate()
            .map(|(i, (key, value))| bar(name_of(&key), value, i, "entries", None))
            .collect::<Result<_>>()?;
        return Ok((bars, true));
    }

    let values = source
        .items()
        .ok_or_else(|| format!("`{named}` must be a sequence, not {}", source.kind()))?;
    let labels = input.one_each(
        "labels",
        values.len(),
        format_args!("the values number {}", values.len()),
    )?;
    let bars = values
        .into_iter()
        .enumerate()
        .map(|(i, value)| {
            let label = labels
                .as_ref()
                .map_or_else(|| format!("[{i}]"), |labels| name_of(&labels[i]));
            bar(
                label,
                value,
                i,
                "values",
                path.map(|path| format!("{path}[{i}]")),
            )
        })
        .collect::<Result<_>>()?;
    Ok((bars, false))
}
