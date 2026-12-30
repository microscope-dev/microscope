use microscope_visualizer::{
    Anchor, Context, Drawing, Input, Line, Marks, Rect, Result, Stroke, Text,
    stats::quantile,
    text::{num, short},
    ticks::nice,
    value::{Total, Value, numbers},
};

use crate::chart::{ChartFrame, brief, clamped_width, finite_bounds, log_count_ticks, say};

const HEIGHT: f64 = 260.0;
const MOST_BINS: f64 = 200.0;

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
    let frame = ChartFrame::new(clamped_width(ctx), HEIGHT, 56.0, 16.0, 44.0, 26.0);

    let most = counts
        .iter()
        .chain(before.iter().flatten())
        .copied()
        .fold(1.0, f64::max);
    let y_axis = if log {
        log_count_ticks(most)
    } else {
        nice(0.0, most)
    };
    let to_y = |count: f64| match log {
        true if count <= 0.0 => frame.bottom,
        true => frame.bottom - count.log10() / y_axis.hi.log10() * (frame.bottom - frame.top),
        false => frame.bottom - count / y_axis.hi * (frame.bottom - frame.top),
    };
    let (xlo, xhi) = (edges[0], edges[counts.len()]);
    let to_x = |v: f64| frame.left + (v - xlo) / (xhi - xlo) * (frame.right - frame.left);

    let mut marks = Marks::new();
    frame.draw_y_grid(&mut marks, theme, &y_axis.ticks, to_y);
    let x_ticks: Vec<f64> = nice(xlo, xhi)
        .ticks
        .into_iter()
        .filter(|t| (xlo..=xhi).contains(t))
        .collect();
    frame.draw_x_ticks(
        &mut marks,
        theme,
        &x_ticks,
        to_x,
        false,
        frame.bottom + 16.0,
    );

    let mut running = 0.0;
    for (k, &count) in counts.iter().enumerate() {
        running += count;
        let (x0, x1) = (to_x(edges[k]), to_x(edges[k + 1]));
        let share = if n > 0.0 { 100.0 * running / n } else { 0.0 };
        let close = if k == counts.len() - 1 { "]" } else { ")" };
        let x = x0 + 0.5;
        let w = (x1 - x0 - 1.0).max(0.5);
        let y = to_y(count);
        let h = (frame.bottom - y).max(0.0);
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
        let mut outline = vec![[frame.left, frame.bottom]];
        for (k, &count) in before.iter().enumerate() {
            let y = to_y(count);
            outline.push([to_x(edges[k]), y]);
            outline.push([to_x(edges[k + 1]), y]);
        }
        outline.push([frame.right, frame.bottom]);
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
        let end = x > frame.right - 60.0;
        let tip = format!("{name} {}", say(at));
        marks.add(
            Line::new([x, frame.top - 6.0], [x, frame.bottom])
                .stroke(Stroke::new(theme.ink).width(1.0).dashes(&[3.0, 2.0]))
                .tooltip(tip.clone()),
        );
        marks.add(
            Text::new(
                [
                    if end { x - 3.0 } else { x + 3.0 },
                    frame.top - 8.0 - row * 12.0,
                ],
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
    Ok(frame.finish(marks, caption))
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
    let (mut lo, mut hi) = finite_bounds(work.iter().copied()).unwrap_or((0.0, 1.0));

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
