use microscope_visualizer::{
    Anchor, Circle, Color, Context, Drawing, Input, Line, Marks, Polygon, Rect, Result, Stroke,
    Text,
    text::{len, short},
    ticks::{Axis, label, nice, ten},
    value::{Value, entries, exact, numbers},
};

use crate::histogram::shorten;

const HEIGHT: f64 = 260.0;
const TOP: f64 = 26.0;
const LEFT: f64 = 56.0;

struct Series<'a> {
    name: String,
    values: Vec<f64>,
    raw: Value<'a>,
    hue: usize,
}

impl Series<'_> {
    fn say(&self, i: usize) -> String {
        exact(&self.raw, i, self.values[i])
    }
}

/// The samples that share a pixel column.
#[derive(Clone, Copy)]
struct Span {
    column: usize,
    first: usize,
    last: usize,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let series = series_of(&raw)?;
    let ghosts = ctx
        .previous
        .as_ref()
        .and_then(|old| series_of(&old.raw()).ok())
        .unwrap_or_default();
    let xs = raw
        .get("x")
        .map(|x| numbers("line-plot", Some(x), "x"))
        .transpose()?;
    let count = series
        .iter()
        .map(|line| line.values.len())
        .max()
        .unwrap_or(0);
    if let Some(xs) = &xs
        && series.iter().any(|line| line.values.len() != xs.len())
    {
        return Err(format!(
            "`x` holds {} numbers, but the values number {count}",
            xs.len()
        ));
    }
    let log = raw.flag("log");
    let usable = |v: f64| v.is_finite() && !(log && v <= 0.0);
    let width = f64::from(ctx.width.clamp(320, 1600));
    let right = width - if series.len() > 1 { 74.0 } else { 64.0 };
    let bottom = HEIGHT - 24.0;
    let columns = (right - LEFT).floor().max(1.0);

    let every = || {
        series
            .iter()
            .chain(&ghosts)
            .flat_map(|line| line.values.iter().copied())
            .filter(|&v| usable(v))
    };
    let (mut lo, mut hi) = every().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
        (if v < lo { v } else { lo }, if v > hi { v } else { hi })
    });
    if lo > hi {
        (lo, hi) = if log { (1.0, 10.0) } else { (0.0, 1.0) };
    }
    let axis = if log {
        log_ticks(lo, hi)
    } else {
        Axis::around(lo, hi)
    };
    let to_y = |v: f64| {
        let t = if log {
            (v.log10() - axis.lo.log10()) / (axis.hi.log10() - axis.lo.log10())
        } else {
            axis.place(v)
        };
        bottom - t * (bottom - TOP)
    };

    let mut sorted = true;
    let x_axis = if let Some(xs) = &xs {
        let finite = xs.iter().copied().filter(|v| v.is_finite());
        let (mut lo, mut hi) = finite.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (if v < lo { v } else { lo }, if v > hi { v } else { hi })
        });
        sorted = (1..xs.len()).all(|i| !(xs[i].is_finite() && xs[i] < xs[i - 1]));
        if lo > hi {
            (lo, hi) = (0.0, 1.0);
        }
        if lo == hi {
            lo -= 1.0;
            hi += 1.0;
        }
        Axis::around(lo, hi)
    } else {
        let last = count.saturating_sub(1).max(1) as f64;
        Axis {
            lo: 0.0,
            hi: last,
            ticks: nice(0.0, last)
                .ticks
                .into_iter()
                .filter(|t| t.fract() == 0.0 && (0.0..=last).contains(t))
                .collect(),
        }
    };
    let to_x =
        |i: usize| LEFT + x_axis.place(xs.as_ref().map_or(i as f64, |xs| xs[i])) * (right - LEFT);

    // Past one sample a pixel, keep each column's first, last, least and greatest.
    let spans = (count as f64 > columns && sorted).then(|| {
        let mut spans: Vec<Span> = Vec::new();
        for i in 0..count {
            let column = (to_x(i) - LEFT).floor().max(0.0).min(columns - 1.0) as usize;
            match spans.last_mut() {
                Some(span) if span.column == column => span.last = i,
                _ => spans.push(Span {
                    column,
                    first: i,
                    last: i,
                }),
            }
        }
        spans
    });
    let follow = |values: &[f64]| Trace::of(values, spans.as_deref(), &to_x, &to_y, &usable);

    let mut marks = Marks::new();
    for &tick in &axis.ticks {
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
        marks.add(
            Text::new(
                [LEFT + x_axis.place(tick) * (right - LEFT), bottom + 16.0],
                label(tick),
            )
            .anchor(Anchor::BaselineCenter)
            .size(11.0)
            .fill(theme.ink3),
        );
    }

    let mut ghosted = false;
    for ghost in &ghosts {
        if !series
            .iter()
            .find(|line| line.name == ghost.name)
            .is_some_and(|now| now.values.len() == ghost.values.len())
        {
            continue;
        }
        ghosted = true;
        for points in follow(&ghost.values).lines {
            marks.add(
                Line::through(points)
                    .stroke(Stroke::new(theme.ink3).width(1.0))
                    .opacity(0.6),
            );
        }
    }
    let (mut nans, mut infinities) = (0, 0);
    for line in &series {
        let color = theme.series(line.hue);
        let trace = follow(&line.values);
        nans += trace.nans;
        infinities += trace.infinities.len();
        for band in trace.bands {
            marks.add(Polygon::new(band).fill(color).opacity(0.18));
        }
        for points in trace.lines {
            marks.add(Line::through(points).stroke(Stroke::new(color).width(2.0)));
        }
        if spans.is_none() && count > 1 && (right - LEFT) / (count - 1) as f64 >= 6.0 {
            for (i, &v) in line.values.iter().enumerate().filter(|(_, v)| usable(**v)) {
                let x = to_x(i);
                if x.is_finite() {
                    marks.add(
                        Circle::new([x, to_y(v)], 3.0)
                            .fill(color)
                            .stroke(Stroke::new(theme.surface).width(1.5)),
                    );
                }
            }
        }
        for (i, up) in trace.infinities {
            let x = to_x(i);
            if !x.is_finite() {
                continue;
            }
            let (y, back, sign) = if up {
                (TOP, 5.0, "+")
            } else {
                (bottom, -5.0, "-")
            };
            marks.add(
                Polygon::new(vec![[x - 4.0, y + back], [x + 4.0, y + back], [x, y]])
                    .fill(color)
                    .tooltip(format!("[{i}] {}: {sign}∞", line.name)),
            );
        }
    }

    // An unseen mark over each column says what it holds.
    let hit_spans = spans.clone().unwrap_or_else(|| {
        (0..count)
            .map(|i| Span {
                column: i,
                first: i,
                last: i,
            })
            .collect()
    });
    let path = ctx
        .host()
        .path("values")
        .filter(|_| series.len() == 1 && raw.get("values").is_some());
    for Span {
        column,
        first,
        last,
    } in hit_spans
    {
        let (left, end) = if spans.is_some() {
            (LEFT + column as f64, LEFT + column as f64 + 1.0)
        } else {
            (
                if column == 0 {
                    LEFT
                } else {
                    f64::midpoint(to_x(column - 1), to_x(column))
                },
                if column == count - 1 {
                    right
                } else {
                    f64::midpoint(to_x(column), to_x(column + 1))
                },
            )
        };
        let mut lines = vec![if first == last {
            format!("[{first}]")
        } else {
            format!("[{first}…{last}]")
        }];
        if let (Some(xs), Some(raw_x), true) = (&xs, raw.get("x"), first == last) {
            lines[0] += &format!(" x = {}", exact(raw_x, first, xs[first]));
        }
        for line in &series {
            lines.push(if first == last {
                format!(
                    "{}: {}",
                    line.name,
                    if first < line.values.len() {
                        line.say(first)
                    } else {
                        "undefined".to_owned()
                    }
                )
            } else {
                match extremes(&line.values, first, last) {
                    None => format!("{}: no number", line.name),
                    Some((min, max)) => format!(
                        "{}: min {} at [{min}], max {} at [{max}]",
                        line.name,
                        line.say(min),
                        line.say(max)
                    ),
                }
            });
        }
        if left.is_finite() && end.is_finite() {
            let w = (end - left).max(0.5);
            marks.add(
                Rect::new(left..left + w, TOP..bottom)
                    .fill(Color::TRANSPARENT)
                    .tooltip(lines.join("\n"))
                    .shows_path(
                        path.filter(|_| first == last)
                            .map(|path| format!("{path}[{first}]")),
                    ),
            );
        }
    }

    if series.len() > 1 || ghosted {
        let mut x = LEFT;
        let keys = series
            .iter()
            .map(|line| (line.name.as_str(), theme.series(line.hue)))
            .chain(ghosted.then_some(("stop before", theme.ink3)));
        for (name, stroke) in keys {
            marks
                .add(Line::new([x, 10.0], [x + 12.0, 10.0]).stroke(Stroke::new(stroke).width(2.0)));
            marks.add(
                Text::new([x + 16.0, 10.0], name)
                    .anchor(Anchor::Left)
                    .size(11.0)
                    .fill(theme.ink2),
            );
            x += 28.0 + len(name) as f64 * 6.5;
        }
    }
    let mut ends: Vec<(&Series<'_>, f64, f64)> = series
        .iter()
        .filter_map(|line| {
            line.values
                .iter()
                .rev()
                .copied()
                .find(|&v| usable(v))
                .map(|v| (line, v, to_y(v)))
        })
        .collect();
    ends.sort_by(|a, b| a.2.total_cmp(&b.2));
    for k in 1..ends.len() {
        ends[k].2 = ends[k].2.max(ends[k - 1].2 + 13.0);
    }
    for (line, v, y) in ends {
        marks.add(
            Line::new([right + 4.0, y], [right + 12.0, y])
                .stroke(Stroke::new(theme.series(line.hue)).width(2.0)),
        );
        marks.add(
            Text::new([right + 15.0, y], label(v))
                .anchor(Anchor::Left)
                .size(11.0)
                .mono()
                .fill(theme.ink),
        );
    }

    let mut caption = vec![if series.len() > 1 {
        format!("{} series × {count}", series.len())
    } else {
        format!("n={count}")
    }];
    let ranges: Vec<(&Series<'_>, usize, usize)> = series
        .iter()
        .filter_map(|line| {
            extremes(&line.values, 0, line.values.len().checked_sub(1)?)
                .map(|(min, max)| (line, min, max))
        })
        .collect();
    let who = |line: &Series<'_>| {
        if series.len() > 1 {
            format!("{} ", line.name)
        } else {
            String::new()
        }
    };
    if let (Some((low, min, _)), Some((high, _, max))) = (
        ranges.iter().reduce(|best, r| {
            if r.0.values[r.1] < best.0.values[best.1] {
                r
            } else {
                best
            }
        }),
        ranges.iter().reduce(|best, r| {
            if r.0.values[r.2] > best.0.values[best.2] {
                r
            } else {
                best
            }
        }),
    ) {
        caption.push(format!(
            "min {}{} at [{min}]",
            who(low),
            shorten(low.say(*min))
        ));
        caption.push(format!(
            "max {}{} at [{max}]",
            who(high),
            shorten(high.say(*max))
        ));
    }
    if let [line] = series.as_slice() {
        let finite = || line.values.iter().copied().filter(|v| v.is_finite());
        if finite().next().is_some() {
            caption.push(format!(
                "mean {}",
                short(finite().sum::<f64>() / finite().count() as f64)
            ));
        }
    }
    if nans > 0 {
        caption.push(format!("{nans} NaN (left as gaps)"));
    }
    if infinities > 0 {
        caption.push(format!("{infinities} ±∞, arrows at the edge"));
    }
    let low = series
        .iter()
        .flat_map(|line| &line.values)
        .filter(|v| log && v.is_finite() && **v <= 0.0)
        .count();
    if low > 0 {
        caption.push(format!("{low} ≤ 0 left out of the log scale"));
    }
    if spans.is_some() {
        caption.push(format!(
            "{} values a column: min/max band",
            short(count as f64 / columns)
        ));
    }
    let given = raw.get("series").and_then(named).map_or(0, |all| all.len());
    if given > series.len() {
        caption.push(format!(
            "{} more series not drawn; the Table has them",
            given - series.len()
        ));
    }
    if log {
        caption.push("log scale".to_owned());
    }
    Ok(Drawing {
        width: width as u32,
        height: HEIGHT as u32,
        caption: Some(caption.join(", ")),
        marks,
    })
}

fn named<'a>(value: &Value<'a>) -> Option<Vec<(Value<'a>, Value<'a>)>> {
    if matches!(value, Value::List(items) if items.is_empty()) {
        Some(Vec::new())
    } else {
        entries(value)
    }
}

fn series_of<'a>(input: &Value<'a>) -> Result<Vec<Series<'a>>> {
    if let Some(raw) = input.get("values") {
        return Ok(vec![Series {
            name: "values".to_owned(),
            values: numbers("line-plot", Some(raw), "values")?,
            raw: raw.clone(),
            hue: 0,
        }]);
    }
    let given = input
        .get("series")
        .ok_or("line-plot takes `values`, or `series`: names and their numbers")?;
    let mut lines = named(given)
        .ok_or("`series` must be a map or a record of names to numbers")?
        .into_iter()
        .map(|(key, raw)| {
            let name = key.str("name").map_or_else(|| key.text(), str::to_owned);
            Ok(Series {
                values: numbers("line-plot", Some(&raw), &format!("series {name}"))?,
                name,
                raw,
                hue: 0,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    lines.truncate(8);
    let mut order: Vec<String> = lines.iter().map(|line| line.name.clone()).collect();
    order.sort_unstable();
    for line in &mut lines {
        line.hue = order
            .iter()
            .position(|name| *name == line.name)
            .unwrap_or(0);
    }
    Ok(lines)
}

/// A line broken at its gaps, with the band its columns cover.
#[derive(Default)]
struct Trace {
    lines: Vec<Vec<[f64; 2]>>,
    bands: Vec<Vec<[f64; 2]>>,
    infinities: Vec<(usize, bool)>,
    nans: usize,
    points: Vec<[f64; 2]>,
    top: Vec<[f64; 2]>,
    base: Vec<[f64; 2]>,
}

impl Trace {
    fn of(
        values: &[f64],
        spans: Option<&[Span]>,
        to_x: &dyn Fn(usize) -> f64,
        to_y: &dyn Fn(f64) -> f64,
        usable: &dyn Fn(f64) -> bool,
    ) -> Self {
        let mut t = Self::default();
        for (i, v) in values.iter().enumerate() {
            if v.is_nan() {
                t.nans += 1;
            } else if v.is_infinite() {
                t.infinities.push((i, *v > 0.0));
            }
        }
        let Some(spans) = spans else {
            for (i, &v) in values.iter().enumerate() {
                let x = to_x(i);
                if usable(v) && x.is_finite() {
                    t.points.push([x, to_y(v)]);
                } else {
                    t.finish();
                }
            }
            t.finish();
            return t;
        };
        for span in spans {
            let held = &values[span.first.min(values.len())..(span.last + 1).min(values.len())];
            let mut good = held.iter().copied().filter(|&v| usable(v));
            if let Some(first) = good.next() {
                let (lo, hi, last) = good.fold((first, first, first), |(lo, hi, _), v| {
                    (if v < lo { v } else { lo }, if v > hi { v } else { hi }, v)
                });
                let x = LEFT + span.column as f64 + 0.5;
                t.points.extend([
                    [x, to_y(first)],
                    [x, to_y(lo)],
                    [x, to_y(hi)],
                    [x, to_y(last)],
                ]);
                t.top.push([x, to_y(hi)]);
                t.base.push([x, to_y(lo)]);
            }
            if held.iter().any(|&v| !usable(v)) {
                t.finish();
            }
        }
        t.finish();
        t
    }

    fn finish(&mut self) {
        let (points, mut ring, base) = (
            std::mem::take(&mut self.points),
            std::mem::take(&mut self.top),
            std::mem::take(&mut self.base),
        );
        if points.len() >= 2 {
            self.lines.push(points);
        }
        if !ring.is_empty() {
            ring.extend(base.into_iter().rev());
            self.bands.push(ring);
        }
    }
}

/// Where the least and greatest numbers are.
fn extremes(values: &[f64], first: usize, last: usize) -> Option<(usize, usize)> {
    (first..=last.min(values.len().checked_sub(1)?))
        .filter(|&i| values[i].is_finite())
        .fold(None, |found, i| {
            Some(found.map_or((i, i), |(min, max)| {
                (
                    if values[i] < values[min] { i } else { min },
                    if values[i] > values[max] { i } else { max },
                )
            }))
        })
}

fn log_ticks(lo: f64, hi: f64) -> Axis {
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
