use std::collections::HashMap;

use microscope_visualizer::{
    Anchor, Circle, Color, Context, Drawing, Input, Line, Marks, Rect, Result, Stroke, Text,
    stats::quantile,
    text::{fits, round, short, truncate},
    ticks::{Axis, label},
    value::{Value, exact, name_of, numbers},
};

const HEIGHT: f64 = 280.0;
const LEFT: f64 = 56.0;
const TOP: f64 = 26.0;
const MOST_OUTLIERS: usize = 1_000;

struct Group {
    name: String,
    stats: Stats,
    select: Option<String>,
}

#[derive(Default)]
struct Stats {
    n: Option<usize>,
    min: f64,
    q1: f64,
    median: f64,
    q3: f64,
    max: f64,
    low: f64,
    high: f64,
    outliers: Vec<f64>,
    odd: usize,
    mean: f64,
    sd: f64,
}

struct Bars {
    each: Option<Vec<(f64, f64)>>,
    label: String,
}

fn say(v: f64) -> String {
    exact(&Value::Null, 0, v)
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let named = if raw.get("groups").is_some() {
        "groups"
    } else {
        "values"
    };
    let groups = groups_of(&raw, ctx.host().path(named))?;
    if groups.is_empty() {
        return Err("`groups` holds no groups".to_owned());
    }
    let errors = errors_of(&raw, &groups)?;
    let before: HashMap<String, f64> = ctx
        .previous
        .as_ref()
        .and_then(|old| groups_of(&old.raw(), None).ok())
        .map(|old| old.into_iter().map(|g| (g.name, g.stats.median)).collect())
        .unwrap_or_default();

    let ends = groups
        .iter()
        .flat_map(|g| [g.stats.min, g.stats.max])
        .chain(
            errors
                .each
                .iter()
                .flatten()
                .flat_map(|(mean, half)| [mean - half, mean + half]),
        );
    let (mut lo, mut hi) = ends
        .filter(|v| v.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    if lo > hi {
        (lo, hi) = (0.0, 1.0);
    }

    let width = round(ctx.host().width.clamp(320.0, 1600.0));
    let (right, bottom) = (width - 16.0, HEIGHT - 40.0);
    let axis = Axis::around(lo, hi);
    let to_y = |v: f64| bottom - axis.place(v) * (bottom - TOP);
    let mut marks = Marks::new();
    for &tick in &axis.ticks {
        marks.add(
            Line::new([LEFT, to_y(tick)], [right, to_y(tick)]).stroke(if tick == 0.0 {
                theme.ink3
            } else {
                theme.line
            }),
        );
        marks.add(
            Text::new([LEFT - 6.0, to_y(tick)], label(tick))
                .size(11.0)
                .anchor(Anchor::Right)
                .fill(theme.ink3),
        );
    }

    let slot = (right - LEFT) / groups.len() as f64;
    let bar = (slot * 0.4).clamp(6.0, 36.0);
    let (blue, orange) = (theme.series(0), theme.series(1));
    let (mut outliers, mut hidden) = (0, 0);
    for (
        k,
        Group {
            name,
            stats,
            select,
        },
    ) in groups.iter().enumerate()
    {
        let middle = LEFT + slot * k as f64 + slot / 2.0;
        let error = errors.each.as_ref().map(|each| each[k]);
        let cx = middle - if error.is_some() { bar / 2.0 } else { 0.0 };

        for (from, to) in [(stats.q3, stats.high), (stats.q1, stats.low)] {
            marks.add(Line::new([cx, to_y(from)], [cx, to_y(to)]).stroke(theme.ink2));
            marks.add(
                Line::new([cx - bar / 4.0, to_y(to)], [cx + bar / 4.0, to_y(to)])
                    .stroke(theme.ink2),
            );
        }
        let mut summary =
            vec![name.clone() + &stats.n.map(|n| format!(": n={n}")).unwrap_or_default()];
        for (what, v) in [
            ("min", stats.min),
            ("q1", stats.q1),
            ("median", stats.median),
            ("q3", stats.q3),
            ("max", stats.max),
        ] {
            summary.push(format!("{what} {}", say(v)));
        }
        if stats.n.is_some() {
            summary.push(format!(
                "whiskers {} to {}",
                say(stats.low),
                say(stats.high)
            ));
        }
        let box_top = to_y(stats.q3);
        let box_h = (to_y(stats.q1) - box_top).max(1.0);
        marks.add(
            Rect::new(cx - bar / 2.0..cx + bar / 2.0, box_top..box_top + box_h)
                .rounded(2.0)
                .fill(blue)
                .opacity(0.85)
                .stroke(Stroke::new(blue).width(1.2))
                .tooltip(summary.join("\n"))
                .shows_path(select.clone()),
        );
        marks.add(
            Line::new(
                [cx - bar / 2.0, to_y(stats.median)],
                [cx + bar / 2.0, to_y(stats.median)],
            )
            .stroke(Stroke::new(theme.surface).width(2.5)),
        );

        if let Some(&was) = before
            .get(name)
            .filter(|was| was.is_finite() && **was != stats.median)
        {
            marks.add(
                Line::new(
                    [cx - bar / 2.0 - 6.0, to_y(was)],
                    [cx - bar / 2.0 - 1.0, to_y(was)],
                )
                .stroke(Stroke::new(theme.ink).width(2.0))
                .tooltip(format!("{name}: median {} at the stop before", say(was))),
            );
        }
        for &outlier in stats.outliers.iter().take(MOST_OUTLIERS) {
            marks.add(
                Circle::new([cx, to_y(outlier)], 2.5)
                    .fill(Color::NONE)
                    .stroke(theme.ink2)
                    .tooltip(format!("{name}: outlier {}", say(outlier))),
            );
        }
        outliers += stats.outliers.len();
        hidden += stats.outliers.len().saturating_sub(MOST_OUTLIERS);

        if let Some((mean, half)) = error {
            let ex = cx + bar / 2.0 + 10.0;
            let (high, low) = (to_y(mean + half), to_y(mean - half));
            let title = format!(
                "{name}: mean {} {} ({} to {})",
                short(mean),
                errors.label,
                short(mean - half),
                short(mean + half)
            );
            marks.add(
                Line::new([ex, high], [ex, low])
                    .stroke(Stroke::new(orange).width(1.5))
                    .tooltip(title.clone()),
            );
            for y in [high, low] {
                marks.add(
                    Line::new([ex - 4.0, y], [ex + 4.0, y]).stroke(Stroke::new(orange).width(1.5)),
                );
            }
            marks.add(
                Circle::new([ex, to_y(mean)], 3.0)
                    .fill(orange)
                    .stroke(Stroke::new(theme.surface).width(1.5))
                    .tooltip(title),
            );
        }
        marks.add(
            Text::new([middle, bottom + 15.0], truncate(name, fits(slot, 6.4)))
                .size(11.0)
                .anchor(Anchor::BaselineCenter)
                .fill(theme.ink2)
                .tooltip(name.clone()),
        );
        if let Some(n) = stats.n {
            marks.add(
                Text::new([middle, bottom + 28.0], format!("n={n}"))
                    .size(10.0)
                    .anchor(Anchor::BaselineCenter)
                    .fill(theme.ink3),
            );
        }
    }
    if errors.each.is_some() {
        marks.add(
            Line::new([right - 110.0, 10.0], [right - 98.0, 10.0])
                .stroke(Stroke::new(orange).width(2.0)),
        );
        marks.add(
            Text::new([right - 94.0, 10.0], format!("mean {}", errors.label))
                .size(11.0)
                .anchor(Anchor::Left)
                .fill(theme.ink2),
        );
    }

    let mut caption = vec![format!(
        "{} {}",
        groups.len(),
        if groups.len() == 1 { "group" } else { "groups" }
    )];
    if groups.iter().any(|g| g.stats.n.is_some()) {
        caption.extend([
            "quartiles: linear (type 7)".to_owned(),
            "whiskers: 1.5 × IQR".to_owned(),
        ]);
    }
    let undrawn = if hidden > 0 {
        format!(" ({hidden} counted but not drawn)")
    } else {
        String::new()
    };
    caption.push(format!(
        "{outliers} {}{undrawn}",
        if outliers == 1 { "outlier" } else { "outliers" }
    ));
    let odd: usize = groups.iter().map(|g| g.stats.odd).sum();
    if odd > 0 {
        caption.push(format!("{odd} NaN or ±∞ left out"));
    }
    if !before.is_empty() {
        caption.push("tick = median at the stop before".to_owned());
    }
    Ok(Drawing {
        width: (width as u32).max(1),
        height: HEIGHT as u32,
        caption: Some(caption.join(", ")),
        marks,
    })
}

fn groups_of(input: &Value<'_>, path: Option<&str>) -> Result<Vec<Group>> {
    let is_entry = |item: &Value<'_>| {
        matches!(
            item,
            Value::List(pair)
                if matches!(
                    pair.as_slice(),
                    [key, group]
                        if key.count().is_none()
                            && (group.count().is_some() || matches!(group, Value::Record(_)))
                )
        )
    };
    let part = |inside: String| path.map(|path| format!("{path}{inside}"));
    let named: Vec<(String, Value<'_>, Option<String>)> =
        match input.get("groups").or_else(|| input.get("values")) {
            Some(Value::Map(pairs)) => pairs
                .iter()
                .map(|(key, group)| (name_of(key), group.clone(), None))
                .collect(),
            Some(Value::List(items)) if !items.is_empty() && items.iter().all(is_entry) => items
                .iter()
                .filter_map(|pair| Some((name_of(&pair.item(0)?), pair.item(1)?, None)))
                .collect(),
            Some(Value::List(items)) => {
                let labels = input.one_each(
                    "labels",
                    items.len(),
                    format_args!("there are {} groups", items.len()),
                )?;
                let name = |i: usize| {
                    labels
                        .as_ref()
                        .map_or_else(|| format!("[{i}]"), |labels| name_of(&labels[i]))
                };
                items
                    .iter()
                    .enumerate()
                    .map(|(i, group)| (name(i), group.clone(), part(format!("[{i}]"))))
                    .collect()
            }
            Some(Value::Record(members)) => members
                .iter()
                .map(|(key, group)| {
                    let plain = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                    let select = if plain {
                        path.map(|path| {
                            if path.is_empty() {
                                (*key).to_owned()
                            } else {
                                format!("{path}.{key}")
                            }
                        })
                    } else {
                        None
                    };
                    ((*key).to_owned(), group.clone(), select)
                })
                .collect(),
            _ => {
                return Err(
                    "box-plot takes `groups`: a map, record, or array of samples or summaries"
                        .to_owned(),
                );
            }
        };
    named
        .into_iter()
        .map(|(name, group, select)| {
            Ok(Group {
                stats: stats_of(&group, &name)?,
                name,
                select,
            })
        })
        .collect()
}

fn stats_of(group: &Value<'_>, name: &str) -> Result<Stats> {
    if let Value::Record(_) = group {
        let read = |member: &str| {
            group
                .num(member)
                .ok_or_else(|| format!("group {name}'s summary needs `{member}`, a number"))
        };
        let (min, max) = (read("min")?, read("max")?);
        return Ok(Stats {
            min,
            q1: read("q1")?,
            median: read("median")?,
            q3: read("q3")?,
            max,
            low: min,
            high: max,
            ..Stats::default()
        });
    }
    let raw = numbers("box-plot", Some(group), &format!("group {name}"))?;
    let mut work: Vec<f64> = raw.iter().copied().filter(|v| v.is_finite()).collect();
    let n = work.len();
    if n == 0 {
        return Err(format!("group {name} holds no finite samples"));
    }
    let mean = work.iter().sum::<f64>() / n as f64;
    let [q1, median, q3] = [0.25, 0.5, 0.75].map(|p| quantile(&mut work, p));
    let fence = 1.5 * (q3 - q1);

    let mut stats = Stats {
        n: Some(n),
        q1,
        median,
        q3,
        mean,
        odd: raw.len() - n,
        min: f64::INFINITY,
        max: f64::NEG_INFINITY,
        low: f64::INFINITY,
        high: f64::NEG_INFINITY,
        ..Stats::default()
    };
    let mut squares = 0.0;
    for v in work {
        stats.min = least(stats.min, v);
        stats.max = most(stats.max, v);
        squares += (v - mean) * (v - mean);
        if v < q1 - fence || v > q3 + fence {
            stats.outliers.push(v);
        } else {
            stats.low = least(stats.low, v);
            stats.high = most(stats.high, v);
        }
    }
    stats.sd = if n > 1 {
        (squares / (n - 1) as f64).sqrt()
    } else {
        0.0
    };
    Ok(stats)
}

/// `min` and `max`, with -0 below 0 as in JavaScript.
fn least(a: f64, b: f64) -> f64 {
    if a.total_cmp(&b).is_lt() { a } else { b }
}
fn most(a: f64, b: f64) -> f64 {
    if a.total_cmp(&b).is_gt() { a } else { b }
}

fn errors_of(input: &Value<'_>, groups: &[Group]) -> Result<Bars> {
    let (each, named) = match input.get("error") {
        None => (None, ""),
        Some(Value::Str(kind @ ("sd" | "ci95"))) => {
            let each = groups
                .iter()
                .map(|Group { name, stats, .. }| {
                    let n = stats.n.ok_or_else(|| {
                        format!("`error = \"{kind}\"` needs samples, and group {name} is a summary")
                    })?;
                    Ok((
                        stats.mean,
                        if *kind == "sd" {
                            stats.sd
                        } else {
                            1.96 * stats.sd / (n as f64).sqrt()
                        },
                    ))
                })
                .collect::<Result<_>>()?;
            (Some(each), if *kind == "sd" { "±1 sd" } else { "95% CI" })
        }
        given => {
            let (halves, means) = (
                numbers("box-plot", given, "error")?,
                numbers("box-plot", input.get("mean"), "mean")?,
            );
            if halves.len() != groups.len() || means.len() != groups.len() {
                return Err("`mean` and `error` hold one number per group".to_owned());
            }
            (Some(means.into_iter().zip(halves).collect()), "± error")
        }
    };
    Ok(Bars {
        each,
        label: input.str("error_label").unwrap_or(named).to_owned(),
    })
}
