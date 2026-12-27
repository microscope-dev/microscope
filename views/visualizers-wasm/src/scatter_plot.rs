use std::collections::BTreeMap;

use microscope_visualizer::{
    Anchor, Circle, Context, Drawing, Image, Input, Line, Marks, Pixels, Rect, Result, Stroke,
    Text,
    text::{len, round},
    ticks::{Axis, label},
    value::{Value, exact, name_of, numbers},
};

use crate::histogram::shorten;

const HEIGHT: f64 = 300.0;
const LEFT: f64 = 56.0;
const TOP: f64 = 22.0;
const MOST_DOTS: usize = 10_000;
const MOST_TRAILS: usize = 2_000;

struct Points<'a> {
    x: Vec<f64>,
    y: Vec<f64>,
    raw_x: Value<'a>,
    raw_y: Value<'a>,
    pairs: bool,
}

impl Points<'_> {
    fn at(&self, i: usize) -> Option<(f64, f64)> {
        Some((self.x[i], self.y[i])).filter(|(x, y)| x.is_finite() && y.is_finite())
    }
    fn say_x(&self, i: usize) -> String {
        exact(&self.raw_x, i, self.x[i])
    }
    fn say_y(&self, i: usize) -> String {
        exact(&self.raw_y, i, self.y[i])
    }
}

/// The three commonest groups. The rest are "other".
#[derive(Default)]
struct Groups {
    names: Vec<String>,
    seen: Vec<String>,
    of: Vec<Option<usize>>,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let points = points_of(&raw)?;
    let n = points.x.len();
    let groups = groups_of(&raw, n)?;
    let labels = raw.one_each("labels", n, format_args!("the points number {n}"))?;
    let usable: Vec<usize> = (0..n).filter(|&i| points.at(i).is_some()).collect();
    // Where each extreme is, first one wins.
    let ends = |values: &[f64]| {
        usable
            .iter()
            .fold(None, |found: Option<(usize, usize)>, &i| {
                Some(found.map_or((i, i), |(lo, hi)| {
                    (
                        if values[i] < values[lo] { i } else { lo },
                        if values[i] > values[hi] { i } else { hi },
                    )
                }))
            })
    };
    let (x_ends, y_ends) = (ends(&points.x), ends(&points.y));
    let axis = |values: &[f64], ends: Option<(usize, usize)>| {
        ends.map_or_else(
            || Axis::around(0.0, 1.0),
            |(lo, hi)| Axis::around(values[lo], values[hi]),
        )
    };
    let (x_axis, y_axis) = (axis(&points.x, x_ends), axis(&points.y, y_ends));

    let width = f64::from(ctx.width.clamp(320, 1600));
    let (right, bottom) = (width - 16.0, HEIGHT - 26.0);
    let to_x = |v: f64| LEFT + x_axis.place(v) * (right - LEFT);
    let to_y = |v: f64| bottom - y_axis.place(v) * (bottom - TOP);

    let mut marks = Marks::new();
    for &tick in &y_axis.ticks {
        let y = to_y(tick);
        marks.add(Line::new([LEFT, y], [right, y]).stroke(if tick == 0.0 {
            theme.ink3
        } else {
            theme.line
        }));
        marks.add(
            Text::new([LEFT - 6.0, y], label(tick))
                .anchor(Anchor::Right)
                .size(11.0)
                .fill(theme.ink3),
        );
    }
    for &tick in &x_axis.ticks {
        let x = to_x(tick);
        marks.add(Line::new([x, TOP], [x, bottom]).stroke(if tick == 0.0 {
            theme.ink3
        } else {
            theme.line
        }));
        marks.add(
            Text::new([x, bottom + 16.0], label(tick))
                .anchor(Anchor::BaselineCenter)
                .size(11.0)
                .fill(theme.ink3),
        );
    }

    let hue = |group: Option<usize>| group.map_or(theme.ink3, |g| theme.series(g));
    if n > MOST_DOTS {
        // Too many for dots: count them by pixel.
        let (columns, rows) = (
            round(right - LEFT).max(1.0) as usize,
            round(bottom - TOP).max(1.0) as usize,
        );
        let mut counts = vec![0u32; columns * rows];
        for (x, y) in usable.iter().filter_map(|&i| points.at(i)) {
            let (c, r) = ((to_x(x) - LEFT).floor(), (to_y(y) - TOP).floor());
            if !c.is_finite() || !r.is_finite() {
                continue;
            }
            let (c, r) = (c as usize, r as usize);
            counts[r.min(rows - 1) * columns + c.min(columns - 1)] += 1;
        }
        let most = f64::from(counts.iter().copied().max().unwrap_or(0)).ln_1p();
        let most = if most == 0.0 { 1.0 } else { most };
        let [r, g, b] = theme.series(0).channels();
        let pixels: Vec<u8> = counts
            .iter()
            .flat_map(|&count| {
                if count == 0 {
                    [0; 4]
                } else {
                    [
                        r,
                        g,
                        b,
                        round(60.0 + 195.0 * (f64::from(count).ln_1p() / most)) as u8,
                    ]
                }
            })
            .collect();
        marks.add(
            Image::new(
                Rect::new(LEFT..right, TOP..bottom),
                &Pixels::rgba(columns, pixels),
            )
            .tooltip("points"),
        );
    } else {
        if n <= MOST_TRAILS
            && let Some(old) = ctx
                .previous
                .as_ref()
                .and_then(|old| points_of(&old.raw()).ok())
                .filter(|old| old.x.len() == n)
        {
            for ((x0, y0), (x1, y1)) in (0..n)
                .filter_map(|i| old.at(i).zip(points.at(i)))
                .filter(|(from, to)| from != to)
            {
                marks.add(
                    Line::new([to_x(x0), to_y(y0)], [to_x(x1), to_y(y1)])
                        .stroke(Stroke::new(theme.ink3).width(1.0))
                        .opacity(0.7),
                );
            }
        }
        let values_path = ctx.host().path("values").filter(|_| points.pairs);
        for &i in &usable {
            let name = labels
                .as_ref()
                .map(|labels| format!(" {}", name_of(&labels[i])))
                .unwrap_or_default();
            let group = groups
                .seen
                .get(i)
                .map(|group| format!(" ({group})"))
                .unwrap_or_default();
            marks.add(
                Circle::new([to_x(points.x[i]), to_y(points.y[i])], 4.0)
                    .fill(hue(groups.of.get(i).copied().flatten()))
                    .stroke(Stroke::new(theme.surface).width(1.5))
                    .tooltip(format!(
                        "[{i}]{name}: x {}, y {}{group}",
                        points.say_x(i),
                        points.say_y(i)
                    ))
                    .shows_path(values_path.map(|path| format!("{path}[{i}]"))),
            );
        }
    }

    let count = |g: usize| groups.of.iter().filter(|of| **of == Some(g)).count();
    let other = groups.of.iter().filter(|of| of.is_none()).count();
    let mut caption = vec![format!("n={n}")];
    if !groups.names.is_empty() {
        let mut x = LEFT;
        let keys = groups
            .names
            .iter()
            .enumerate()
            .map(|(g, name)| (name.as_str(), Some(g)))
            .chain((other > 0).then_some(("other", None)));
        for (name, group) in keys {
            marks.add(Circle::new([x + 4.0, 10.0], 4.0).fill(hue(group)));
            marks.add(
                Text::new([x + 12.0, 10.0], name)
                    .anchor(Anchor::Left)
                    .size(11.0)
                    .fill(theme.ink2),
            );
            x += 26.0 + len(name) as f64 * 6.5;
        }
        let named = groups
            .names
            .iter()
            .enumerate()
            .map(|(g, name)| format!("{name} {}", count(g)))
            .collect::<Vec<_>>()
            .join(", ");
        caption.push(format!(
            "groups: {named}{}",
            if other > 0 {
                format!(", other {other}")
            } else {
                String::new()
            }
        ));
    }
    if let (Some((x0, x1)), Some((y0, y1))) = (x_ends, y_ends) {
        caption.push(format!(
            "x {} to {}",
            shorten(points.say_x(x0)),
            shorten(points.say_x(x1))
        ));
        caption.push(format!(
            "y {} to {}",
            shorten(points.say_y(y0)),
            shorten(points.say_y(y1))
        ));
    }
    if usable.len() < n {
        caption.push(format!("{} with NaN or ±∞, not drawn", n - usable.len()));
    }
    if n > MOST_DOTS {
        caption.push("one image: darker pixels hold more points".to_owned());
    }
    Ok(Drawing {
        width: width as u32,
        height: HEIGHT as u32,
        caption: Some(caption.join(", ")),
        marks,
    })
}

fn points_of<'a>(input: &Value<'a>) -> Result<Points<'a>> {
    if let (Some(raw_x), Some(raw_y)) = (input.get("x"), input.get("y")) {
        let (x, y) = (
            numbers("scatter-plot", Some(raw_x), "x")?,
            numbers("scatter-plot", Some(raw_y), "y")?,
        );
        if x.len() != y.len() {
            return Err(format!("`x` holds {} numbers and `y` {}", x.len(), y.len()));
        }
        return Ok(Points {
            x,
            y,
            raw_x: raw_x.clone(),
            raw_y: raw_y.clone(),
            pairs: false,
        });
    }
    let Some(Value::List(values)) = input.get("values") else {
        return Err("scatter-plot takes `x` and `y`, or `values`: pairs of numbers".to_owned());
    };
    let (raw_x, raw_y): (Vec<_>, Vec<_>) = values
        .iter()
        .enumerate()
        .map(|(i, point)| {
            let part = |k: usize| {
                match point {
                    Value::Record(members) => members.get(k).map(|(_, v)| v.clone()),
                    _ => point.item(k),
                }
                .filter(|v| v.number().is_some())
            };
            part(0).zip(part(1)).ok_or_else(|| {
                format!("scatter-plot draws pairs of numbers, and `values[{i}]` is not one")
            })
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    let plain = |raw: &[Value<'_>]| raw.iter().filter_map(Value::number).collect();
    Ok(Points {
        x: plain(&raw_x),
        y: plain(&raw_y),
        raw_x: Value::List(raw_x),
        raw_y: Value::List(raw_y),
        pairs: true,
    })
}

fn groups_of(input: &Value<'_>, n: usize) -> Result<Groups> {
    let Some(items) = input.one_each("group", n, format_args!("the points number {n}"))? else {
        return Ok(Groups {
            of: vec![Some(0); n],
            ..Groups::default()
        });
    };
    let seen: Vec<String> = items.iter().map(name_of).collect();
    let mut tally = BTreeMap::new();
    for name in &seen {
        *tally.entry(name.clone()).or_insert(0) += 1;
    }
    let mut names: Vec<(String, i32)> = tally.into_iter().collect();
    names.sort_by_key(|a| std::cmp::Reverse(a.1));
    let mut names: Vec<String> = names.into_iter().take(3).map(|(name, _)| name).collect();
    names.sort_unstable();
    let of = seen
        .iter()
        .map(|name| names.iter().position(|n| n == name))
        .collect();
    Ok(Groups { names, seen, of })
}
