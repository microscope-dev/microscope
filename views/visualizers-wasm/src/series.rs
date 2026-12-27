//! Line, bars, histogram and heatmap panels.

use microscope_visualizer::{
    Anchor, Circle, Color, Context, Drawing, Input, Line, Marks, Rect, Result, Stroke, Text,
    text::{clip, len, num, precise, round},
    ticks::ten,
    time::{edges, iso, nanos},
    value::{Column, Value},
};

struct Row {
    x: f64,
    bucket: f64,
    value: Option<f64>,
}

fn extract_rows<'a>(raw: &Value<'a>, value_field: &str) -> (Vec<Row>, Option<Value<'a>>) {
    match raw.get("rows") {
        Some(Value::Table(table)) => {
            let (c_x, c_bucket, c_val) = (
                table.column("x"),
                table.column("bucket"),
                table.column(value_field),
            );
            let num_at =
                |col: Option<&Column<'a>>, i: usize| col.and_then(|c| c.data.cell(i).number());
            let rows = (0..table.row_count)
                .map(|i| Row {
                    x: num_at(c_x, i).unwrap_or(0.0),
                    bucket: num_at(c_bucket, i).unwrap_or(0.0),
                    value: num_at(c_val, i),
                })
                .collect();
            let first_time = if table.row_count > 0 {
                Some(table.cell(0, "time").unwrap_or(Value::Null))
            } else {
                None
            };
            (rows, first_time)
        }
        Some(Value::List(list)) => {
            let rows = list
                .iter()
                .map(|row| Row {
                    x: row.num("x").unwrap_or(0.0),
                    bucket: row.num("bucket").unwrap_or(0.0),
                    value: row.num(value_field),
                })
                .collect();
            let first_time = list
                .first()
                .map(|first| first.get("time").cloned().unwrap_or(Value::Null));
            (rows, first_time)
        }
        _ => (Vec::new(), None),
    }
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let raw = input.raw();
    let size = (
        ctx.width,
        raw.num("height").ok_or("no height")?.round() as u32,
    );
    let (width, height) = (f64::from(size.0), f64::from(size.1));
    let theme = &ctx.theme;
    let projection = raw.str("projection").unwrap_or("");
    let (heat, histogram, line_chart) = (
        projection == "heatmap",
        projection == "histogram",
        projection == "line",
    );
    let units = |name: &str| {
        raw.get("units")
            .and_then(|units| units.str(name))
            .unwrap_or("")
    };
    let (rows, first_time) = extract_rows(&raw, if heat || histogram { "count" } else { "value" });
    let axes = height >= 120.0 && width >= 180.0;
    let mut p = Panel {
        width,
        height,
        marks: Marks::new(),
        ink: theme.ink2,
        last_band: None,
    };

    let (mut min, mut max, mut peak, mut total) = (f64::INFINITY, f64::NEG_INFINITY, 0, 0.0);
    for (i, value) in rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| Some((i, row.value?)))
    {
        min = min.min(value);
        if value > max {
            max = value;
            peak = i;
        }
        total += value;
    }

    // Times and bucket boundaries are the left edges of cells. Missing cells stay empty.
    let stride = if histogram {
        1.0
    } else {
        raw.num("stride")
            .unwrap_or_else(|| spacing(rows.iter().map(|row| row.x)))
    };
    let duration = raw.num("extent").unwrap_or(0.0) + stride;
    let scale = if nanos(units("time")) { 1.0 } else { 1e6 };
    let mut origin = 0;
    if let (false, Some(first_time)) = (histogram, first_time.as_ref()) {
        let (from, to) = edges(first_time, rows[0].x, duration, units("time"));
        origin = from;
        if to > from {
            p.marks
                .add(Rect::new(0.0..width, 0.0..height).shows_time(from..to));
        }
    }
    if min == f64::INFINITY {
        let caption = if rows.is_empty() {
            "No data"
        } else {
            "No values"
        };
        p.text(width / 2.0, height / 2.0, caption, Anchor::Center);
        return Ok(Drawing {
            width: size.0,
            height: size.1,
            caption: Some(caption.to_owned()),
            marks: p.marks,
        });
    }

    let mut bins: Vec<f64> = if heat || histogram {
        rows.iter().map(|row| row.bucket).collect()
    } else {
        Vec::new()
    };
    bins.sort_by(f64::total_cmp);
    bins.dedup();
    let bin_size = spacing(bins.iter().copied());
    let first = bins.first().copied().unwrap_or(0.0);
    let range = bins.last().copied().unwrap_or(0.0) - first + bin_size;
    let top = if axes {
        if heat { 27.0 } else { 17.0 }
    } else {
        height * 0.08
    };
    let bottom = if axes { height - 25.0 } else { height * 0.92 };
    // Bars always start at zero. For narrow line ranges, give small changes room to show.
    let focus = line_chart && max > min && max - min < f64::max(min.abs(), max.abs()) / 2.0;
    let low = if focus { min } else { min.min(0.0) };
    let high = if focus || max > 0.0 {
        max
    } else if low == 0.0 {
        1.0
    } else {
        0.0
    };
    let y = |value: f64| bottom - (value - low) / (high - low) * (bottom - top);
    let bin_y = |bucket: f64| (bottom - (bucket - first) / range * (bottom - top)).max(top);
    let w = width
        * if histogram {
            bin_size / range
        } else {
            stride / duration
        };
    let x = |row: &Row| {
        width
            * if histogram {
                (row.bucket - first) / range
            } else {
                row.x / duration
            }
    };
    let count = |n: f64| amount(n, units("count"), f64::INFINITY);
    let bucket_label = |n: f64| amount(n, units("bucket"), bin_size);
    let metric = |n: f64| amount(n, units("value"), high - low);
    let zone = if axes && !histogram {
        format!(", {}", ctx.zones().name(origin))
    } else {
        String::new()
    };
    let caption = if heat || histogram {
        format!(
            "{} total, peak {} at {}{zone}",
            num(total),
            num(max),
            bucket_label(rows[peak].bucket)
        )
    } else {
        let last = rows
            .last()
            .and_then(|row| row.value)
            .map_or_else(|| "—".to_owned(), metric);
        format!(
            "Latest {last}, min {}, max {}{zone}",
            metric(min),
            metric(max)
        )
    };

    let mut labels = Vec::new();
    if axes {
        let mut next = 0.0;
        if histogram {
            let interval = step(range / (width / 68.0).floor().max(2.0));
            let start = (first / interval).ceil();
            let most = (width / 68.0 + 2.0).floor() as u32;
            for boundary in (0..=most)
                .map(|i| (start + f64::from(i)) * interval)
                .take_while(|b| *b <= first + range)
            {
                p.tick(
                    (boundary - first) / range * width,
                    &bucket_label(boundary),
                    bottom,
                    &mut next,
                );
            }
        } else {
            const ROUND: [f64; 18] = [
                1., 2., 5., 10., 15., 30., 60., 120., 300., 600., 900., 1800., 3600., 7200.,
                14400., 21600., 43200., 86400.,
            ];
            const HOUR: f64 = 3600e9;
            let span = duration * scale;
            let target = span / (width / 74.0).floor().max(2.0);
            let ns = ROUND
                .iter()
                .map(|s| s * 1e9)
                .find(|ns| *ns >= target && target >= 1e9)
                .unwrap_or_else(|| step(target).ceil().max(1.0));
            // Whole hours and days start on the clock people read, not on the one in UTC.
            let start = ctx.zones().wall(origin);
            let mut passed = (-start).rem_euclid(ns as i128) as f64;
            // Ticks over an hour apart move when the clocks change, to stay on the same time of day.
            while passed <= span + if ns > HOUR { HOUR } else { 0.0 } {
                let at = origin + round(passed) as i128;
                let change = if ns > HOUR {
                    ctx.zones().wall(at) - at - (start - origin)
                } else {
                    0
                };
                let delta = passed - change as f64;
                if delta <= span {
                    p.tick(
                        delta / span * width,
                        &clock(ctx.zones().wall(at - change), ns),
                        bottom,
                        &mut next,
                    );
                }
                passed += ns;
            }
        }

        let span = if heat { range } else { high - low };
        let target = span / ((bottom - top) / 32.0).floor().clamp(2.0, 7.0);
        let interval = if histogram && max.fract() == 0.0 {
            step(target).max(1.0)
        } else {
            step(target)
        };
        let start = (if heat { first } else { low } / interval).ceil();
        for value in (0..=7)
            .map(|i| (start + f64::from(i)) * interval)
            .take_while(|v| *v <= if heat { first + range } else { high })
        {
            let at = round(if heat { bin_y(value) } else { y(value) });
            let zero = !heat && value == 0.0;
            p.rect(
                0.0,
                at,
                width,
                1.0,
                if zero { theme.ink2 } else { theme.line },
                if zero { 0.55 } else { 0.8 },
            );
            labels.push((
                at,
                if heat {
                    bucket_label(value)
                } else if histogram {
                    count(value)
                } else {
                    metric(value)
                },
            ));
        }
    } else if !heat && low < 0.0 && high > 0.0 {
        p.rect(0.0, round(y(0.0)), width, 1.0, theme.ink2, 0.5);
    }

    if heat {
        let ramp = theme.heat_palette();
        let top_step = ramp.len().saturating_sub(1) as f64;
        if axes {
            let label = count(max);
            let key = width - 8.0 - ramp.len() as f64 * 11.0 - len(&label) as f64 * 6.4;
            if key > 18.0 {
                p.text(key - 6.0, 10.0, "0", Anchor::Right);
                for (i, &fill) in ramp.iter().enumerate() {
                    p.rect(key + i as f64 * 11.0, 6.0, 10.0, 8.0, fill, 1.0);
                }
                p.text(width - 2.0, 10.0, &label, Anchor::Right);
                if key > 110.0 {
                    p.text(key - 24.0, 10.0, "Count", Anchor::Right);
                }
            }
        }
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|&a, &b| rows[b].bucket.total_cmp(&rows[a].bucket));
        for (i, value) in order.into_iter().filter_map(|i| Some((i, rows[i].value?))) {
            let row = &rows[i];
            let (left, start, end) = (x(row), bin_y(row.bucket + bin_size), bin_y(row.bucket));
            let h = end - start;
            let idx = (round(top_step * (value / if max == 0.0 { 1.0 } else { max }).sqrt())
                as usize)
                .min(ramp.len().saturating_sub(1));
            let shade = ramp.get(idx).copied().unwrap_or(theme.accent);
            p.rect(
                left,
                start,
                w - if w >= 5.0 { 1.0 } else { 0.0 },
                h - if h >= 5.0 { 1.0 } else { 0.0 },
                shade,
                1.0,
            );
            p.hit(start, end, left, width.min(left + w), i);
        }
    } else if line_chart {
        let mut points = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let Some(value) = row.value else {
                p.stroke(&mut points, theme.accent, axes);
                continue;
            };
            let left = x(row);
            let (center, at) = (left + w / 2.0, y(value));
            points.push([center, at]);
            let next = rows.get(i + 1);
            let last = next.is_none_or(|next| {
                next.value.is_none() || (next.x - row.x > 1.5 * stride && x(next) - left > 3.0)
            });
            if w >= 16.0 || (points.len() == 1 && last) || i == rows.len() - 1 {
                p.marks.add(
                    Circle::new([center, at], if axes { 3.0 } else { 2.0 })
                        .fill(theme.accent)
                        .shows_path(Some(format!("rows[{i}]"))),
                );
            }
            // Decimation skips intermediate samples; keep the painted stroke hoverable.
            p.hit(
                0.0,
                height,
                left,
                width.min(next.filter(|_| !last).map_or(left + w, x)),
                i,
            );
            if last {
                p.stroke(&mut points, theme.accent, axes);
            }
        }
    } else {
        let base = y(0.0);
        let gutter = f64::min(6.0, w * if histogram { 0.08 } else { 0.18 });
        let paint = |p: &mut Panel, left: f64, size: f64, value: f64| {
            if value == 0.0 {
                return;
            }
            let h = (y(value) - base).abs();
            p.rect(
                left,
                if value >= 0.0 { base - h } else { base },
                size,
                h,
                if value < 0.0 {
                    theme.changed
                } else {
                    theme.accent
                },
                0.85,
            );
        };
        // Keep both extrema in a dense column without painting thousands of translucent slivers.
        let mut column: Option<(f64, f64, f64)> = None;
        let flush = |p: &mut Panel, column: Option<(f64, f64, f64)>| {
            if let Some((at, positive, negative)) = column {
                paint(p, at, 1.0, positive);
                paint(p, at, 1.0, negative);
            }
        };
        for (i, row) in rows.iter().enumerate() {
            let Some(value) = row.value else { continue };
            let left = x(row);
            if w >= 1.0 {
                paint(&mut p, left + gutter / 2.0, w - gutter, value);
            } else {
                let pixel = (left + w / 2.0).floor();
                if column.is_none_or(|(at, ..)| at != pixel) {
                    flush(&mut p, column.take());
                }
                let (_, positive, negative) = column.unwrap_or((pixel, 0.0, 0.0));
                column = Some((pixel, positive.max(value), negative.min(value)));
            }
            p.hit(0.0, height, left, width.min(left + w), i);
        }
        flush(&mut p, column);
    }

    // Inset labels keep the time scale aligned with other panels across the full viewport.
    for (at, label) in labels {
        let size = len(&label) as f64 * 6.3 + 7.0;
        if size > width / 2.0 {
            continue;
        }
        let left = if histogram || heat { width - size } else { 0.0 };
        let mid = if heat && at < top + 10.0 {
            at + 7.0
        } else {
            at - 7.0
        };
        p.rect(left, mid - 6.0, size, 12.0, theme.surface, 0.88);
        p.text(left + 3.0, mid, &label, Anchor::Left);
    }
    Ok(Drawing {
        width: size.0,
        height: size.1,
        caption: Some(caption),
        marks: p.marks,
    })
}

struct Panel {
    width: f64,
    height: f64,
    marks: Marks,
    ink: Color,
    last_band: Option<(f64, f64, f64)>,
}

impl Panel {
    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64, fill: Color, opacity: f64) {
        if w >= 0.0 && h >= 0.0 {
            self.marks
                .add(Rect::new(x..x + w, y..y + h).fill(fill).opacity(opacity));
        }
    }

    fn text(&mut self, x: f64, y: f64, text: &str, anchor: Anchor) {
        self.marks.add(
            Text::new([x, y], text)
                .anchor(anchor)
                .size(10.0)
                .mono()
                .fill(self.ink),
        );
    }

    /// An x-axis label, unless it would touch the one before.
    fn tick(&mut self, at: f64, label: &str, bottom: f64, next: &mut f64) {
        let width = self.width;
        let half = 3.2 * len(label) as f64 + 2.0;
        let center = at.min(width - half).max(half);
        if half * 2.0 > width || center - half < *next {
            return;
        }
        self.rect(
            round(at).min(width - 1.0),
            bottom + 1.0,
            1.0,
            4.0,
            self.ink,
            0.55,
        );
        self.text(center, self.height - 10.0, label, Anchor::Center);
        *next = center + half + 10.0;
    }

    fn stroke(&mut self, points: &mut Vec<[f64; 2]>, color: Color, axes: bool) {
        let points = std::mem::take(points);
        if points.len() >= 2 {
            self.marks.add(
                Line::through(points).stroke(Stroke::new(color).width(if axes {
                    2.0
                } else {
                    1.6
                })),
            );
        }
    }

    /// Makes a cell answer the pointer. Bands and spans never overlap.
    fn hit(&mut self, top: f64, end: f64, left: f64, right: f64, row: usize) {
        let above = self.last_band.map_or(0.0, |(_, prev_end, _)| prev_end);
        let same = self
            .last_band
            .is_some_and(|(_, prev_end, _)| prev_end == end);
        if !same {
            let band_top = top.max(above);
            if left.max(0.0) >= right || band_top >= end {
                return;
            }
            self.last_band = Some((band_top, end, 0.0));
        }
        if let Some((band_top, band_end, ref mut last_right)) = self.last_band {
            let start = left.max(*last_right);
            if start < right {
                *last_right = right;
                self.marks.add(
                    Rect::new(start..right, band_top..band_end)
                        .shows_path(Some(format!("rows[{row}]"))),
                );
            }
        }
    }
}

/// A quantity with its unit, to enough digits to tell neighbors apart.
fn amount(value: f64, unit: &str, resolution: f64) -> String {
    let magnitude = value.abs();
    let scales: &[(f64, &str)] = match unit {
        "ns" | "nanoseconds" => &[(1e9, "s"), (1e6, "ms"), (1e3, "µs"), (1.0, "ns")],
        "bytes" | "B" => &[
            (1_073_741_824.0, "GiB"),
            (1_048_576.0, "MiB"),
            (1024.0, "KiB"),
            (1.0, "B"),
        ],
        _ => &[],
    };
    let (scale, suffix) = scales
        .iter()
        .find(|(size, _)| magnitude >= *size)
        .or(scales.last())
        .copied()
        .unwrap_or((1.0, unit));
    let n = value / scale;
    let (k, prefix) = match n.abs() {
        a if a >= 1e9 => (1e9, "B"),
        a if a >= 1e6 => (1e6, "M"),
        a if a >= 1e4 => (1e3, "k"),
        _ => (1.0, ""),
    };
    let raw_digits = 2.0 + (magnitude / resolution).log10().ceil();
    let digits = if raw_digits.is_nan() {
        15
    } else {
        raw_digits.clamp(4.0, 15.0) as usize
    };
    let space = if suffix.is_empty() || suffix == "%" {
        ""
    } else {
        " "
    };
    format!(
        "{}{prefix}{space}{}",
        num(precise(n / k, digits)),
        clip(suffix, 32)
    )
}

/// The next of 1, 2, 2.5, 5 or 10 times a power of ten.
fn step(target: f64) -> f64 {
    let base = ten(target.log10().floor());
    [1.0, 2.0, 2.5, 5.0, 10.0]
        .into_iter()
        .map(|n| n * base)
        .find(|step| *step >= target)
        .unwrap_or(target)
}

/// The least gap between neighbors.
fn spacing(values: impl Iterator<Item = f64> + Clone) -> f64 {
    let gap = values
        .clone()
        .zip(values.skip(1))
        .map(|(a, b)| b - a)
        .filter(|gap| *gap > 0.0)
        .fold(f64::INFINITY, f64::min);
    if gap == f64::INFINITY { 1.0 } else { gap }
}

/// A tick's time of day, as fine as the interval needs.
fn clock(wall: i128, interval: f64) -> String {
    let fraction = wall.rem_euclid(1_000_000_000);
    let text = iso((wall - fraction) / 1_000_000);
    match interval {
        i if i >= 86400e9 => text[..10].to_owned(),
        i if i >= 3600e9 => format!("{} {}", &text[5..10], &text[11..16]),
        i if i >= 60e9 => text[11..16].to_owned(),
        i if i >= 1e9 => text[11..19].to_owned(),
        i => {
            let digits = if i >= 1e6 {
                3
            } else if i >= 1e3 {
                6
            } else {
                9
            };
            format!("{}.{}", &text[11..19], &format!("{fraction:09}")[..digits])
        }
    }
}
