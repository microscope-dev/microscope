use microscope_visualizer::{
    Anchor, Context, Drawing, Input, Line, Marks, Rect, Result, Stroke, Text,
    stats::quantile,
    text::{num, precise, short},
    ticks::{Axis, label, nice},
    value::{Total, Value, exact, numbers},
};

const HEIGHT: f64 = 260.0;
const LEFT: f64 = 56.0;
const TOP: f64 = 44.0;
const MOST_BINS: f64 = 200.0;

fn say(v: f64) -> String {
    exact(&Value::Null, 0, v)
}

/// Where a sample falls, so the stop before can use the same bins.
struct Binning {
    lo: f64,
    hi: f64,
    step: f64,
    bins: usize,
}

impl Binning {
    fn count(&self, values: impl Iterator<Item = f64>) -> Vec<f64> {
        let mut counts = vec![0.0; self.bins];
        for v in values.filter(|v| v.is_finite() && (self.lo..=self.hi).contains(v)) {
            counts[(((v - self.lo) / self.step).floor().max(0.0) as usize).min(self.bins - 1)] +=
                1.0;
        }
        counts
    }
}

struct Data {
    edges: Vec<f64>,
    counts: Vec<f64>,
    before: Option<Vec<f64>>,
    quantiles: Vec<(&'static str, f64)>,
    n: f64,
    odd: usize,
    caption: Vec<String>,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let previous = ctx.previous.as_ref().map(Input::raw);
    let data = if raw.get("counts").is_some() {
        binned(&raw, previous.as_ref())?
    } else if raw.get("values").is_some() {
        sampled(&raw, previous.as_ref())?
    } else {
        return Err("histogram takes `values`, raw samples, or `counts` and `edges`".to_owned());
    };
    let Data {
        edges,
        counts,
        before,
        quantiles,
        n,
        odd,
        mut caption,
    } = data;
    let log = raw.flag("log");
    let width = f64::from(ctx.width.clamp(320, 1600));
    let (right, bottom) = (width - 16.0, HEIGHT - 26.0);

    let most = counts
        .iter()
        .chain(before.iter().flatten())
        .copied()
        .fold(1.0, f64::max);
    let y_axis = if log {
        log_ticks(most)
    } else {
        nice(0.0, most)
    };
    let to_y = |count: f64| match log {
        true if count <= 0.0 => bottom,
        true => bottom - count.log10() / y_axis.hi.log10() * (bottom - TOP),
        false => bottom - count / y_axis.hi * (bottom - TOP),
    };
    let (xlo, xhi) = (edges[0], edges[counts.len()]);
    let to_x = |v: f64| LEFT + (v - xlo) / (xhi - xlo) * (right - LEFT);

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
    for tick in nice(xlo, xhi)
        .ticks
        .into_iter()
        .filter(|t| (xlo..=xhi).contains(t))
    {
        marks.add(
            Text::new([to_x(tick), bottom + 16.0], label(tick))
                .anchor(Anchor::BaselineCenter)
                .size(11.0)
                .fill(theme.ink3),
        );
    }

    let mut running = 0.0;
    for (k, &count) in counts.iter().enumerate() {
        running += count;
        let (x0, x1) = (to_x(edges[k]), to_x(edges[k + 1]));
        let share = if n > 0.0 { 100.0 * running / n } else { 0.0 };
        let close = if k == counts.len() - 1 { "]" } else { ")" };
        let x = x0 + 0.5;
        let w = (x1 - x0 - 1.0).max(0.5);
        let y = to_y(count);
        let h = (bottom - y).max(0.0);
        marks.add(
            Rect::new(x..x + w, y..y + h)
                .fill(theme.series(0))
                .tooltip(format!(
                    "[{}, {}{close}: {}, {}% up to here",
                    say(edges[k]),
                    say(edges[k + 1]),
                    num(count),
                    short(share)
                )),
        );
    }
    if let Some(before) = &before {
        let mut outline = vec![[LEFT, bottom]];
        for (k, &count) in before.iter().enumerate() {
            let y = to_y(count);
            outline.push([to_x(edges[k]), y]);
            outline.push([to_x(edges[k + 1]), y]);
        }
        outline.push([right, bottom]);
        marks.add(
            Line::through(outline)
                .stroke(Stroke::new(theme.ink).width(1.0))
                .opacity(0.7)
                .tooltip("the stop before"),
        );
    }

    let (mut last_x, mut row) = (f64::NEG_INFINITY, 0.0);
    for (name, at) in quantiles.into_iter().filter(|(_, at)| at.is_finite()) {
        let x = to_x(at);
        row = if x - last_x < 64.0 { row + 1.0 } else { 0.0 };
        last_x = x;
        let end = x > right - 60.0;
        let tip = format!("{name} {}", say(at));
        marks.add(
            Line::new([x, TOP - 6.0], [x, bottom])
                .stroke(Stroke::new(theme.ink).width(1.0).dashes(&[3.0, 2.0]))
                .tooltip(tip.clone()),
        );
        marks.add(
            Text::new(
                [if end { x - 3.0 } else { x + 3.0 }, TOP - 8.0 - row * 12.0],
                format!("{name} {}", short(at)),
            )
            .anchor(if end {
                Anchor::BaselineRight
            } else {
                Anchor::BaselineLeft
            })
            .size(11.0)
            .fill(theme.ink)
            .tooltip(tip),
        );
    }

    if odd > 0 {
        caption.push(format!("{odd} NaN or ±∞ (not counted)"));
    }
    caption.push(
        if raw.get("counts").is_some() {
            "quantiles interpolate within bins"
        } else {
            "quantiles: linear (type 7)"
        }
        .to_owned(),
    );
    if before.is_some() {
        caption.push("outline = the stop before".to_owned());
    }
    if log {
        caption.push("log counts".to_owned());
    }
    Ok(Drawing {
        width: width as u32,
        height: HEIGHT as u32,
        caption: Some(caption.join(", ")),
        marks,
    })
}

/// The program's own bins.
fn binned(input: &Value<'_>, previous: Option<&Value<'_>>) -> Result<Data> {
    let given = input.get("counts");
    let counts = numbers("histogram", given, "counts")?;
    let edges = numbers("histogram", input.get("edges"), "edges")?;
    if edges.len() != counts.len() + 1 {
        return Err(format!(
            "`edges` holds {}, and `counts` needs {}, one more",
            edges.len(),
            counts.len() + 1
        ));
    }
    if let Some(k) = (1..edges.len())
        .find(|&k| edges[k].partial_cmp(&edges[k - 1]) != Some(std::cmp::Ordering::Greater))
    {
        return Err(format!("`edges` must rise, and edges[{k}] does not"));
    }
    if counts.iter().any(|c| c.is_nan() || *c < 0.0) {
        return Err("`counts` must not be negative".to_owned());
    }

    let n: f64 = counts.iter().sum();
    let quantiles = [("p50", 0.5), ("p90", 0.9), ("p99", 0.99)]
        .map(|(name, p)| (name, binned_quantile(&counts, &edges, p, n)));
    let total = Total::of(given.and_then(Value::items).unwrap_or_default().iter());
    let before = previous
        .and_then(|old| numbers("histogram", old.get("counts"), "counts").ok())
        .filter(|old| old.len() == counts.len());
    let caption = vec![
        format!("n={total}"),
        format!("{} bins as given", counts.len()),
    ];
    Ok(Data {
        edges,
        before,
        quantiles: quantiles.to_vec(),
        n,
        odd: 0,
        caption,
        counts,
    })
}

/// Bins for raw samples.
fn sampled(input: &Value<'_>, previous: Option<&Value<'_>>) -> Result<Data> {
    let raw = numbers("histogram", input.get("values"), "values")?;
    let mut work: Vec<f64> = raw.iter().copied().filter(|v| v.is_finite()).collect();
    let n = work.len();
    let total: f64 = work.iter().sum();
    let (lo, hi) = work
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| {
            (if v < lo { v } else { lo }, if v > hi { v } else { hi })
        });
    let (mut lo, mut hi) = if n == 0 { (0.0, 1.0) } else { (lo, hi) };

    let (bins, how) = if let Some(asked) = input.get("bins") {
        let asked = asked
            .number()
            .filter(|v| !v.is_nan())
            .ok_or("`bins` must be a number")?;
        let bins = asked.floor().clamp(1.0, MOST_BINS);
        (bins, format!("{} bins as asked", num(bins)))
    } else {
        let iqr = if n > 1 {
            quantile(&mut work, 0.75) - quantile(&mut work, 0.25)
        } else {
            0.0
        };
        let fd = if iqr > 0.0 {
            2.0 * iqr / (n as f64).cbrt()
        } else {
            0.0
        };
        let wanted = if fd > 0.0 {
            ((hi - lo) / fd).ceil()
        } else {
            ((n.max(1) as f64).log2() + 1.0).ceil()
        };
        let bins = if wanted.is_nan() {
            MOST_BINS
        } else {
            wanted.clamp(1.0, MOST_BINS)
        };
        (
            bins,
            match fd > 0.0 {
                true if wanted > MOST_BINS => format!(
                    "{} bins (Freedman–Diaconis wanted {})",
                    num(bins),
                    num(wanted)
                ),
                true => format!("{} bins (Freedman–Diaconis)", num(bins)),
                false => format!("{} bins (Sturges: the middle half is one value)", num(bins)),
            },
        )
    };
    if lo == hi {
        lo -= 0.5;
        hi += 0.5;
    }
    let step = (hi - lo) / bins;
    let binning = Binning {
        lo,
        hi,
        step,
        bins: bins as usize,
    };
    let edges = (0..=binning.bins)
        .map(|k| {
            if k == binning.bins {
                hi
            } else {
                lo + k as f64 * step
            }
        })
        .collect();
    let counts = binning.count(work.iter().copied());
    let before = previous
        .and_then(|old| numbers("histogram", old.get("values"), "values").ok())
        .map(|old| binning.count(old.into_iter()));

    let mut caption = vec![format!("n={n}"), format!("{how} of {}", short(step))];
    let mut quantiles = Vec::new();
    if n > 0 {
        for (name, p) in [("p50", 0.5), ("p90", 0.9), ("p99", 0.99)] {
            quantiles.push((name, quantile(&mut work, p)));
        }
        caption.extend([
            format!("min {}", brief(lo)),
            format!("max {}", brief(hi)),
            format!("mean {}", short(total / n as f64)),
        ]);
    }
    Ok(Data {
        edges,
        counts,
        before,
        quantiles,
        n: n as f64,
        odd: raw.len() - n,
        caption,
    })
}

fn binned_quantile(counts: &[f64], edges: &[f64], p: f64, n: f64) -> f64 {
    if n <= 0.0 {
        return f64::NAN;
    }
    let target = p * n;
    let mut running = 0.0;
    for (k, &count) in counts.iter().enumerate() {
        if running + count >= target && count > 0.0 {
            return edges[k] + (target - running) / count * (edges[k + 1] - edges[k]);
        }
        running += count;
    }
    edges[counts.len()]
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

fn log_ticks(most: f64) -> Axis {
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
