use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Image, Input, Line, Marks, Mix, Pixels, Rect, Result, Stroke,
    Text,
    text::{fits, len, round, truncate},
    ticks::label,
    value::{Value, numbers},
};

const MOST_CELLS: usize = 10_000;

struct Grid<'a> {
    rows: usize,
    columns: usize,
    values: Vec<f64>,
    nested: bool,
    raw: Vec<Value<'a>>,
}

impl Grid<'_> {
    fn exact(&self, r: usize, c: usize) -> String {
        let (row, i) = if self.nested {
            (r, c)
        } else {
            (0, r * self.columns + c)
        };
        self.raw[row].item(i).map(|v| v.exact()).unwrap_or_default()
    }
}

struct Ramp {
    diverging: bool,
    log: bool,
    lo: f64,
    hi: f64,
    most: f64,
    ends: [Color; 2],
    signed: [Color; 3],
    none: Color,
    up: Mix,
    below: Mix,
    above: Mix,
}

impl Ramp {
    fn color(&self, v: f64) -> Color {
        let or_one = |span: f64| if span == 0.0 { 1.0 } else { span };
        if v.is_nan() {
            return self.none;
        }
        if v.is_infinite() {
            return if v < 0.0 {
                self.signed[0]
            } else if self.diverging {
                self.signed[2]
            } else {
                self.ends[1]
            };
        }
        if self.diverging {
            return if v < 0.0 {
                self.below.at(-v / self.most)
            } else {
                self.above.at(v / self.most)
            };
        }
        if !self.log {
            return self.up.at((v - self.lo) / or_one(self.hi - self.lo));
        }
        if v <= 0.0 {
            return self.ends[0];
        }
        let (lo, hi) = (self.lo.log10(), self.hi.log10());
        self.up.at((v.log10() - lo)
            / if (hi - lo).is_nan() {
                1.0
            } else {
                or_one(hi - lo)
            })
    }

    fn at(&self, t: f64) -> f64 {
        if self.diverging {
            return -self.most + t * 2.0 * self.most;
        }
        if !self.log {
            return self.lo + t * (self.hi - self.lo);
        }
        let (lo, hi) = (self.lo.log10(), self.hi.log10());
        10f64.powf(lo + t * (hi - lo))
    }
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let grid = grid_of(&raw)?;
    let Grid { rows, columns, .. } = grid;
    let before = ctx
        .previous
        .as_ref()
        .and_then(|old| grid_of(&old.raw()).ok())
        .filter(|old| old.rows == rows && old.columns == columns)
        .map(|old| old.values);
    let moved = |i: usize| {
        before.as_ref().is_some_and(|old| {
            old[i].to_bits() != grid.values[i].to_bits()
                && !(old[i].is_nan() && grid.values[i].is_nan())
        })
    };
    let log = raw.flag("log");

    let usable = grid
        .values
        .iter()
        .filter(|v| v.is_finite() && !(log && **v <= 0.0));
    let (lo, hi) = usable.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| {
        (if v < lo { v } else { lo }, if v > hi { v } else { hi })
    });
    let (lo, hi) = if lo > hi { (0.0, 1.0) } else { (lo, hi) };
    let diverging = raw
        .choice("scale", &["sequential", "diverging"])?
        .map_or(lo < 0.0 && hi > 0.0 && !log, |scale| scale == "diverging");
    let hex = Color::hex;
    let (ends, signed) = if theme.dark {
        (
            [0x1f2a3a, 0x9ec3f2].map(hex),
            [0x4f8fe0, 0x3a3f47, 0xe8615f].map(hex),
        )
    } else {
        (
            [0xeef3fa, 0x174a8b].map(hex),
            [0x2266c4, 0xececec, 0xd23f3e].map(hex),
        )
    };
    let most = f64::max(lo.abs(), hi.abs());
    let ramp = Ramp {
        diverging,
        log,
        lo,
        hi,
        most: if most == 0.0 { 1.0 } else { most },
        ends,
        signed,
        none: theme.line,
        up: Mix::new(ends[0], ends[1]),
        below: Mix::new(signed[1], signed[0]),
        above: Mix::new(signed[1], signed[2]),
    };

    let row_labels = labels_of(&raw, "row_labels", rows)?;
    let column_labels = labels_of(&raw, "column_labels", columns)?;
    let longest = |names: &[String]| names.iter().map(|name| len(name)).max().unwrap_or(0) as f64;
    let width = f64::from(ctx.width.clamp(320, 1600));
    let left = row_labels
        .as_ref()
        .map_or(36.0, |names| (10.0 + longest(names) * 6.4).min(120.0));
    let cell = ((width - left - 12.0) / columns as f64)
        .min(480.0 / rows as f64)
        .clamp(0.25, 28.0);
    let top = 8.0;
    let (grid_width, grid_height) = (cell * columns as f64, cell * rows as f64);
    let mut marks = Marks::new();
    let mut changes = 0;
    let imaged = rows * columns > MOST_CELLS;
    let values = input.get("values");
    let small = |text: String, anchor: Anchor, x: f64, y: f64| {
        Text::new([x, y], text)
            .anchor(anchor)
            .size(10.0)
            .fill(theme.ink3)
    };

    if imaged {
        let across = (grid_width.floor() as usize).clamp(1, columns);
        let down = (grid_height.floor() as usize).clamp(1, rows);
        let mut strongest = vec![f64::NAN; across * down];
        let mut marked = vec![false; across * down];
        for r in 0..rows {
            for c in 0..columns {
                let (i, p) = (
                    r * columns + c,
                    r * down / rows * across + c * across / columns,
                );
                let v = grid.values[i];
                if !v.is_nan() && (strongest[p].is_nan() || v.abs() > strongest[p].abs()) {
                    strongest[p] = v;
                }
                if moved(i) {
                    changes += 1;
                    marked[p] = true;
                }
            }
        }
        let pixels: Vec<u8> = strongest
            .iter()
            .enumerate()
            .flat_map(|(p, &v)| {
                let [r, g, b] = if v.is_nan() {
                    let shade = if (p % across + p / across) % 4 < 2 {
                        255.0
                    } else {
                        200.0
                    };
                    theme
                        .line
                        .channels()
                        .map(|c| round(f64::from(c) * shade / 255.0) as u8)
                } else {
                    ramp.color(v).channels()
                };
                [r, g, b, 255]
            })
            .collect();
        let over = Rect::new(left..left + grid_width, top..top + grid_height);
        let what = if across < columns || down < rows {
            "each pixel the largest of its cells"
        } else {
            "cells"
        };
        marks.add(Image::new(over.clone(), &Pixels::rgba(across, pixels)).tooltip(what));
        if changes > 0 {
            let [r, g, b] = theme.ink.channels();
            let shade = |&m: &bool| if m { [r, g, b, 200] } else { [0; 4] };
            marks.add(Image::new(
                over,
                &Pixels::rgba(across, marked.iter().flat_map(shade).collect::<Vec<_>>()),
            ));
        }
    } else {
        let inset = if cell > 4.0 { 0.5 } else { 0.0 };
        for r in 0..rows {
            for c in 0..columns {
                let i = r * columns + c;
                let v = grid.values[i];
                let (x, y) = (left + c as f64 * cell, top + r as f64 * cell);
                let row = row_labels
                    .as_ref()
                    .map_or_else(|| format!("[{r}]"), |names| names[r].clone());
                let column = column_labels
                    .as_ref()
                    .map_or_else(|| format!("[{c}]"), |names| format!(" {}", names[c]));
                let source = values.as_ref().and_then(|all| {
                    if grid.nested {
                        all.at(r)?.at(c)
                    } else {
                        all.at(i)
                    }
                });
                let mut square = Rect::new(
                    x + inset..x + inset + (cell - inset * 2.0),
                    y + inset..y + inset + (cell - inset * 2.0),
                )
                .fill(ramp.color(v))
                .tooltip(format!("{row}{column}: {}", grid.exact(r, c)));
                if let Some(source) = &source {
                    square = square.shows(source);
                }
                marks.add(square);
                if v.is_nan() {
                    let (low, high) =
                        ([x + inset, y + cell - inset], [x + cell - inset, y + inset]);
                    marks.add(Line::new(low, high).stroke(theme.ink3));
                }
                if moved(i) {
                    changes += 1;
                    let side = (cell - 1.5).max(0.5);
                    let ring = Rect::new(x + 0.75..x + 0.75 + side, y + 0.75..y + 0.75 + side);
                    marks.add(ring.stroke(Stroke::new(theme.ink).width(1.5)));
                }
            }
        }
    }

    for r in (0..rows).step_by(round_step(13.0 / cell)) {
        let name = row_labels
            .as_ref()
            .map_or_else(|| r.to_string(), |names| names[r].clone());
        let name = truncate(&name, fits(left - 6.0, 6.0));
        let y = top + r as f64 * cell + cell / 2.0;
        marks.add(small(name, Anchor::Right, left - 4.0, y));
    }
    let widest = column_labels
        .as_ref()
        .map_or_else(|| columns.to_string().len() as f64, |names| longest(names));
    for c in (0..columns).step_by(round_step((widest * 6.0 + 10.0) / cell)) {
        let name = column_labels
            .as_ref()
            .map_or_else(|| c.to_string(), |names| names[c].clone());
        let x = left + c as f64 * cell + cell / 2.0;
        marks.add(small(
            name,
            Anchor::BaselineCenter,
            x,
            top + grid_height + 12.0,
        ));
    }

    const STEPS: usize = 64;
    let (ly, lw) = (
        top + grid_height + 24.0,
        (grid_width / 2.0).clamp(100.0, 200.0),
    );
    let ramped: Vec<u8> = (0..STEPS)
        .flat_map(|k| {
            let [r, g, b] = ramp
                .color(ramp.at(k as f64 / (STEPS - 1) as f64))
                .channels();
            [r, g, b, 255]
        })
        .collect();
    marks.add(
        Image::new(
            Rect::new(left..left + lw, ly..ly + 8.0),
            &Pixels::rgba(STEPS, ramped),
        )
        .smooth(),
    );
    let ends = if diverging {
        vec![
            (0.0, Anchor::BaselineLeft, format!("-{}", label(ramp.most))),
            (0.5, Anchor::BaselineCenter, "0".to_owned()),
            (1.0, Anchor::BaselineRight, label(ramp.most)),
        ]
    } else {
        vec![
            (0.0, Anchor::BaselineLeft, label(lo)),
            (1.0, Anchor::BaselineRight, label(hi)),
        ]
    };
    for (t, anchor, text) in ends {
        marks.add(small(text, anchor, left + t * lw, ly + 20.0));
    }
    let nans = grid.values.iter().filter(|v| v.is_nan()).count();
    let infinite = grid.values.iter().filter(|v| v.is_infinite()).count();
    let mut lx = left + lw + 16.0;
    if nans > 0 {
        marks.add(Rect::new(lx..lx + 10.0, ly..ly + 8.0).fill(theme.line));
        marks.add(Line::new([lx, ly + 8.0], [lx + 10.0, ly]).stroke(theme.ink3));
        marks.add(small(
            "NaN".to_owned(),
            Anchor::BaselineLeft,
            lx + 14.0,
            ly + 7.0,
        ));
        lx += 48.0;
    }
    if changes > 0 {
        let ring = Rect::new(lx..lx + 10.0, ly - 0.5..ly + 8.5);
        marks.add(ring.stroke(Stroke::new(theme.ink).width(1.5)));
        marks.add(small(
            "changed".to_owned(),
            Anchor::BaselineLeft,
            lx + 14.0,
            ly + 7.0,
        ));
    }

    let kind = if diverging {
        "diverging around 0"
    } else if log {
        "sequential (log)"
    } else {
        "sequential"
    };
    let mut caption = vec![
        format!("{rows} × {columns} cells"),
        kind.to_owned(),
        format!("min {}", label(lo)),
        format!("max {}", label(hi)),
    ];
    if nans > 0 {
        caption.push(format!("{nans} NaN (hatched)"));
    }
    if infinite > 0 {
        caption.push(format!("{infinite} ±∞ (at the ramp's ends)"));
    }
    if imaged && (grid_width.floor() < columns as f64 || grid_height.floor() < rows as f64) {
        caption.push("each pixel the largest of its cells".to_owned());
    }
    if before.is_some() {
        caption.push(if changes == 0 {
            "unchanged since the stop before".to_owned()
        } else {
            format!("{changes} changed since the stop before")
        });
    }
    Ok(Drawing {
        width: width as u32,
        height: (ly + 30.0).ceil() as u32,
        caption: Some(caption.join(", ")),
        marks,
    })
}

fn grid_of<'a>(input: &Value<'a>) -> Result<Grid<'a>> {
    let values = input
        .get("values")
        .ok_or("heatmap takes `values`: numbers with `columns`, or an array of rows")?;
    if let Value::List(lines) = values
        && !lines.is_empty()
        && lines.iter().all(|row| row.count().is_some())
    {
        let rows = lines
            .iter()
            .enumerate()
            .map(|(r, row)| numbers("heatmap", Some(row), &format!("values[{r}]")))
            .collect::<Result<Vec<_>>>()?;
        let columns = rows[0].len();
        if let Some((r, row)) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.len() != columns)
        {
            return Err(format!(
                "row {r} holds {}, and row 0 holds {columns}",
                row.len()
            ));
        }
        return Ok(Grid {
            rows: rows.len(),
            columns,
            values: rows.concat(),
            nested: true,
            raw: lines.clone(),
        });
    }
    let flat = numbers("heatmap", Some(values), "values")?;
    let columns = input
        .num("columns")
        .filter(|c| c.fract() == 0.0 && *c >= 1.0)
        .ok_or("`columns` must be a positive whole number when `values` is not rows")?
        as usize;
    if flat.len() % columns != 0 {
        return Err(format!(
            "`values` holds {}, which is not rows of {columns}",
            flat.len()
        ));
    }
    Ok(Grid {
        rows: flat.len() / columns,
        columns,
        values: flat,
        nested: false,
        raw: vec![values.clone()],
    })
}

fn labels_of(input: &Value<'_>, name: &str, n: usize) -> Result<Option<Vec<String>>> {
    let items = input.one_each(name, n, format_args!("there are {n}"))?;
    Ok(items.map(|items| {
        items
            .iter()
            .map(|item| item.str("name").map_or_else(|| item.text(), str::to_owned))
            .collect()
    }))
}

fn round_step(least: f64) -> usize {
    (0..)
        .flat_map(|power| [1, 2, 5].map(|step| step * 10usize.pow(power)))
        .find(|&step| step as f64 >= least)
        .unwrap_or(1)
}
