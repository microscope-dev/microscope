use std::collections::HashMap;
use std::f64::consts::PI;

use microscope_visualizer::{
    Anchor, Context, Drawing, Input, Line, Marks, Path, Result, Text,
    text::{descending, fits, fixed, num, precise, round, truncate},
    value::{Total, Value, entries, name_of},
};

const HEIGHT: f64 = 260.0;
const MOST: usize = 7;
const GAP: f64 = 2.0;

#[derive(Clone)]
struct Slice<'a> {
    label: String,
    value: f64,
    raw: Value<'a>,
    select: Option<String>,
}

struct Wedge {
    label: String,
    value: f64,
    text: String,
    select: Option<String>,
    other: bool,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let slices = slices_of(
        &raw,
        ctx.host().path(if raw.get("entries").is_some() {
            "entries"
        } else {
            "values"
        }),
    )?;
    let sum = |slices: &[Slice<'_>]| slices.iter().map(|s| s.value).sum::<f64>();
    let mut shares = HashMap::new();
    if let Some(old) = ctx
        .previous
        .as_ref()
        .and_then(|old| slices_of(&old.raw(), None).ok())
    {
        let total = sum(&old);
        if total > 0.0 {
            shares.extend(old.into_iter().map(|s| (s.label, s.value / total)));
        }
    }

    let total = sum(&slices);
    let mut drawn = slices.clone();
    drawn.sort_by(|a, b| descending(a.value, b.value).then_with(|| a.label.cmp(&b.label)));
    let rest = drawn.split_off(if drawn.len() > MOST + 1 {
        MOST
    } else {
        drawn.len()
    });
    // Colors follow names, never ranks, so a slice keeps its color between stops.
    let mut names: Vec<&str> = drawn.iter().map(|s| s.label.as_str()).collect();
    names.sort_unstable();

    let mut all: Vec<Wedge> = drawn
        .iter()
        .map(|s| Wedge {
            label: s.label.clone(),
            value: s.value,
            text: s.raw.text(),
            select: s.select.clone(),
            other: false,
        })
        .collect();
    if !rest.is_empty() {
        all.push(Wedge {
            label: format!("Other ({})", rest.len()),
            value: sum(&rest),
            text: exact_sum(&rest),
            select: None,
            other: true,
        });
    }

    let width = round(ctx.host().width.clamp(320.0, 1200.0));
    let (cx, cy) = (width / 2.0, HEIGHT / 2.0);
    let outer = f64::min(92.0, HEIGHT / 2.0 - 34.0);
    let inner = outer * 0.62;
    let mut marks = Marks::new();

    let mut angle = -PI / 2.0;
    let mut labels = Vec::new();
    for slice in &all {
        let share = if total > 0.0 {
            slice.value / total
        } else {
            0.0
        };
        let sweep = share * PI * 2.0;
        let (start, end) = (angle, angle + sweep);
        angle = end;
        if slice.value <= 0.0 {
            continue;
        }

        let pad = f64::min(sweep / 4.0, GAP / 2.0 / outer);
        let pad_in = f64::min(sweep / 4.0, GAP / 2.0 / inner);
        let change = shares
            .get(&slice.label)
            .map(|was| format!("\n{} since the stop before", points(share - was)))
            .unwrap_or_default();
        let d_attribute = if slices.len() == 1 {
            ring(cx, cy, outer, inner)
        } else {
            wedge(
                cx,
                cy,
                outer,
                inner,
                [start + pad, end - pad],
                [start + pad_in, end - pad_in],
            )
        };
        marks.add(
            Path::raw(d_attribute)
                .fill(if slice.other {
                    theme.ink3
                } else {
                    theme.series(
                        names
                            .iter()
                            .position(|name| *name == slice.label)
                            .unwrap_or(0),
                    )
                })
                .tooltip(format!(
                    "{}: {} ({}){change}",
                    slice.label,
                    slice.text,
                    percent(share)
                ))
                .shows_path(slice.select.clone()),
        );
        if share >= 0.04 {
            labels.push((slice, share, f64::midpoint(start, end)));
        }
    }

    for side in [1.0, -1.0] {
        let mut here: Vec<_> = labels
            .iter()
            .filter(|(.., middle)| (if middle.cos() >= 0.0 { 1.0 } else { -1.0 }) == side)
            .map(|&(slice, share, middle)| {
                (slice, share, middle, cy + (outer + 14.0) * middle.sin())
            })
            .collect();
        here.sort_by(|a, b| a.3.total_cmp(&b.3));
        for k in 1..here.len() {
            here[k].3 = here[k].3.max(here[k - 1].3 + 26.0);
        }
        for (slice, share, middle, y) in here {
            let x = cx + (outer + 14.0) * middle.cos();
            let anchor = if side > 0.0 {
                Anchor::BaselineLeft
            } else {
                Anchor::BaselineRight
            };
            marks.add(
                Line::new(
                    [
                        cx + (outer + 2.0) * middle.cos(),
                        cy + (outer + 2.0) * middle.sin(),
                    ],
                    [x - side * 3.0, y],
                )
                .stroke(theme.ink3),
            );
            marks.add(
                Text::new(
                    [x, y - 2.0],
                    truncate(&slice.label, fits(width / 2.0 - outer - 30.0, 6.4)),
                )
                .size(11.0)
                .anchor(anchor)
                .fill(theme.ink2)
                .tooltip(slice.label.clone()),
            );
            marks.add(
                Text::new(
                    [x, y + 11.0],
                    format!("{} ({})", slice.text, percent(share)),
                )
                .size(11.0)
                .mono()
                .anchor(anchor)
                .fill(theme.ink),
            );
        }
    }

    let whole = exact_sum(&slices);
    marks.add(
        Text::new([cx, cy - 2.0], whole.clone())
            .size(15.0)
            .mono()
            .anchor(Anchor::BaselineCenter)
            .fill(theme.ink)
            .tooltip(format!("total {whole}")),
    );
    marks.add(
        Text::new([cx, cy + 14.0], "total")
            .size(11.0)
            .anchor(Anchor::BaselineCenter)
            .fill(theme.ink3),
    );

    let mut caption = vec![
        format!(
            "{} {}",
            slices.len(),
            if slices.len() == 1 { "slice" } else { "slices" }
        ),
        format!("total {whole}"),
    ];
    if !rest.is_empty() {
        let share = sum(&rest) / if total == 0.0 { 1.0 } else { total };
        caption.push(format!(
            "{} largest + Other ({}, {})",
            drawn.len(),
            rest.len(),
            percent(share)
        ));
    }
    if labels.len() < all.iter().filter(|s| s.value > 0.0).count() {
        caption.push("slices under 4%: hover or the Table".to_owned());
    }
    if !shares.is_empty() {
        caption.push("titles give each share's change".to_owned());
    }
    Ok(Drawing {
        width: (width as u32).max(1),
        height: HEIGHT as u32,
        caption: Some(caption.join(", ")),
        marks,
    })
}

fn slices_of<'a>(input: &Value<'a>, path: Option<&str>) -> Result<Vec<Slice<'a>>> {
    let source = input
        .get("entries")
        .or_else(|| input.get("values"))
        .ok_or("donut-chart takes `values`, or `entries`: labels and their numbers")?;
    let listed: Vec<(String, Value<'_>, Option<String>)> = if let Some(pairs) = entries(source) {
        pairs
            .into_iter()
            .map(|(key, value)| (name_of(&key), value, None))
            .collect()
    } else {
        let values = source
            .items()
            .ok_or("donut-chart's values must be a sequence, map, or record")?;
        let labels = input
            .get("labels")
            .map(|labels| labels.items().ok_or("`labels` must be a sequence"))
            .transpose()?;
        values
            .into_iter()
            .enumerate()
            .map(|(i, value)| {
                let label = labels.as_ref().map_or_else(
                    || format!("[{i}]"),
                    |labels| {
                        labels
                            .get(i)
                            .map_or_else(|| "undefined".to_owned(), name_of)
                    },
                );
                (label, value, path.map(|path| format!("{path}[{i}]")))
            })
            .collect()
    };
    listed
        .into_iter()
        .map(|(label, raw, select)| {
            let value = raw
                .number()
                .ok_or_else(|| format!("donut-chart draws numbers, and {label} is not one"))?;
            if !value.is_finite() || value < 0.0 {
                return Err(format!(
                    "a donut shows shares, and {label} is {}; Draw as… bar-chart shows any number",
                    raw.text()
                ));
            }
            Ok(Slice {
                label,
                value,
                raw,
                select,
            })
        })
        .collect()
}

fn wedge(
    cx: f64,
    cy: f64,
    outer: f64,
    inner: f64,
    [a0, a1]: [f64; 2],
    [b0, b1]: [f64; 2],
) -> String {
    let point = |r: f64, a: f64| {
        format!(
            "{} {}",
            fixed(cx + r * a.cos(), 2),
            fixed(cy + r * a.sin(), 2)
        )
    };
    let (large, large_in) = (u8::from(a1 - a0 > PI), u8::from(b1 - b0 > PI));
    format!(
        "M{} A{outer} {outer} 0 {large} 1 {} L{} A{inner} {inner} 0 {large_in} 0 {} Z",
        point(outer, a0),
        point(outer, a1),
        point(inner, b1),
        point(inner, b0)
    )
}

fn ring(cx: f64, cy: f64, outer: f64, inner: f64) -> String {
    let circle = |r: f64, sweep: u8| {
        format!(
            "M{} {cy} A{r} {r} 0 1 {sweep} {} {cy} A{r} {r} 0 1 {sweep} {} {cy} Z",
            cx - r,
            cx + r,
            cx - r
        )
    };
    format!("{} {}", circle(outer, 1), circle(inner, 0))
}

fn exact_sum(slices: &[Slice<'_>]) -> String {
    match Total::of(slices.iter().map(|s| &s.raw)) {
        Total::Float(v) => num(precise(v, 6)),
        whole => whole.to_string(),
    }
}

fn percent(share: f64) -> String {
    format!("{}%", num(precise(share * 100.0, 3)))
}

fn points(change: f64) -> String {
    let value = precise(change * 100.0, 3);
    format!(
        "{}{} points",
        if value > 0.0 { "+" } else { "" },
        num(value)
    )
}
