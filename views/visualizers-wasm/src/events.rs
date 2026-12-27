//! Logs, traces, timeline and waterfall panels.

use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Input, Marks, Rect, Result, Text,
    text::{clip, duration, len, num, precise, truncate},
    time::{digits, edges, iso, nanos},
    value::Value,
};

struct Panel<'a> {
    width: f64,
    marks: Marks,
    ctx: &'a Context<'a>,
}

impl Panel<'_> {
    fn rect(&mut self, [x, y, w, h]: [f64; 4], fill: Color, opacity: f64, radius: f64) {
        if w > 0.0 && h >= 0.0 {
            self.marks.add(
                Rect::new(x..x + w, y..y + h)
                    .rounded(radius)
                    .fill(fill)
                    .opacity(opacity),
            );
        }
    }

    /// Text cut to the room it has.
    fn text(&mut self, x: f64, y: f64, room: f64, label: &str, font: Font) {
        let limit = (room / (font.size * 0.61)).floor().min(1024.0);
        if limit < 1.0 {
            return;
        }
        self.marks.add(
            Text::new([x, y], truncate(label, limit as usize))
                .mono()
                .anchor(font.anchor)
                .size(font.size)
                .weight(font.weight)
                .fill(font.fill),
        );
    }

    fn clock(&self, time: &Value<'_>, unit: &str, digits: usize) -> String {
        epoch(time, unit).map_or_else(
            || "—".to_owned(),
            |ns| iso(self.ctx.zones().wall(ns).div_euclid(1_000_000))[11..11 + digits].to_owned(),
        )
    }
}

#[derive(Clone, Copy)]
struct Font {
    fill: Color,
    size: f64,
    weight: u16,
    anchor: Anchor,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let size = (
        ctx.width,
        raw.num("height").ok_or("no height")?.round() as u32,
    );
    let (width, height) = (f64::from(size.0), f64::from(size.1));
    let projection = raw.str("projection").unwrap_or("");
    let rows = raw.get("rows").and_then(Value::items).unwrap_or_default();
    let unit = |name: &str| raw.get("units").and_then(|units| units.str(name));
    let (time_unit, cost_unit) = (unit("time").unwrap_or(""), unit("duration").unwrap_or(""));
    let font = |fill: Color| Font {
        fill,
        size: 11.0,
        weight: 400,
        anchor: Anchor::Left,
    };
    let mut p = Panel {
        width,
        marks: Marks::new(),
        ctx,
    };
    if rows.is_empty() {
        p.text(6.0, height / 2.0, width - 12.0, "No data", font(theme.ink2));
        return Ok(Drawing {
            width: size.0,
            height: size.1,
            caption: Some("No data".to_owned()),
            marks: p.marks,
        });
    }

    let (logs, traces) = (projection == "logs", projection == "traces");
    let count = raw.num("rowCount").unwrap_or(rows.len() as f64);
    let noun = match projection {
        "logs" => "log",
        "traces" => "trace",
        "waterfall" => "span",
        _ => "event",
    };
    let mut caption = format!(
        "{} {noun}{}",
        num(count),
        if count == 1.0 { "" } else { "s" }
    );
    let clock_digits = if width >= 340.0 {
        12
    } else if width >= 224.0 {
        8
    } else {
        0
    };
    let timestamp = match clock_digits {
        12 => 92.0,
        8 => 64.0,
        _ => 0.0,
    };
    let service = if unit("service").is_some() && width >= 460.0 {
        f64::min(160.0, width * 0.2)
    } else {
        0.0
    };
    let meter = if traces && width >= 350.0 {
        f64::min(136.0, width * 0.18)
    } else {
        0.0
    };
    let peak = raw.num("peak").unwrap_or(0.0);
    let extent = raw.num("extent").unwrap_or(0.0);
    if logs || traces {
        if let Some(first) = rows[0]
            .get("time")
            .filter(|_| clock_digits > 0)
            .and_then(|time| epoch(time, time_unit))
        {
            caption += &format!(", {}", ctx.zones().name(first));
        }
        if meter > 0.0 && peak > 0.0 {
            caption += &format!(", max {}", cost(Some(peak), cost_unit));
        }
    } else {
        caption += &format!(", {} elapsed", cost(Some(extent), cost_unit));
        if extent > 0.0 {
            let (from, to) = edges(
                rows[0].get("time").unwrap_or(&Value::Null),
                rows[0].num("x").unwrap_or(0.0),
                extent,
                time_unit,
            );
            if to > from {
                p.marks
                    .add(Rect::new(0.0..width, 0.0..height).shows_time(from..to));
            }
        }
        let ticks = if width >= 480.0 { 4 } else { 2 };
        for i in 1..ticks {
            p.rect(
                [width * f64::from(i) / f64::from(ticks), 0.0, 1.0, height],
                theme.line,
                1.0,
                0.0,
            );
        }
    }

    let (step, top) = (
        raw.num("step").unwrap_or(24.0),
        raw.num("top").unwrap_or(0.0),
    );
    for (i, row) in rows.iter().enumerate() {
        let y = top + i as f64 * step;
        let mid = y + step / 2.0;
        let (mut left, mut right) = (0.0, width);
        let said = |name: &str| row.get(name).map_or_else(|| "—".to_owned(), Value::text);
        let held = |name: &str| {
            row.get(name)
                .map(Value::text)
                .filter(|text| !text.is_empty())
        };
        p.rect([0.0, y + step - 1.0, width, 1.0], theme.line, 0.65, 0.0);

        if logs || traces {
            let mut x = 6.0;
            if timestamp > 0.0 {
                let clock = p.clock(
                    row.get("time").unwrap_or(&Value::Null),
                    time_unit,
                    clock_digits,
                );
                p.text(x, mid, timestamp, &clock, font(theme.ink2));
                x += timestamp;
            }
            if logs {
                x = level(&mut p, row, x, y, step);
            }
            if service > 0.0 {
                p.text(
                    x,
                    mid,
                    service - 10.0,
                    &said("service"),
                    Font {
                        weight: 600,
                        ..font(theme.ink2)
                    },
                );
                x += service;
            }
            if logs {
                let link = row.str("link").filter(|_| width >= 340.0);
                p.text(
                    x,
                    mid,
                    width - x - if link.is_some() { 106.0 } else { 6.0 },
                    &said("message"),
                    Font {
                        size: 12.0,
                        ..font(theme.ink)
                    },
                );
                if let Some(link) = link {
                    p.text(
                        width - 6.0,
                        mid,
                        94.0,
                        &format!("Trace …{link}"),
                        Font {
                            weight: 500,
                            anchor: Anchor::Right,
                            ..font(theme.accent)
                        },
                    );
                }
            } else {
                let taken = row.num("duration");
                let cost = cost(taken, cost_unit);
                let end = width
                    - 6.0
                    - f64::max(
                        if width < 160.0 { 44.0 } else { 76.0 },
                        len(&cost) as f64 * 7.0 + 6.0,
                    )
                    - meter;
                let label = held("label").or_else(|| held("service").filter(|_| service == 0.0));
                if end - x >= 128.0 || label.is_none() {
                    let id = said("trace");
                    let short = if len(&id) > 10 {
                        format!("…{}", &id[id.len() - 8..])
                    } else {
                        id
                    };
                    p.text(x, mid, end - x - 6.0, &short, font(theme.accent));
                    x += 78.0;
                }
                if let Some(label) = label {
                    p.text(
                        x,
                        mid,
                        end - x - 8.0,
                        &label,
                        Font {
                            size: 12.0,
                            ..font(theme.ink)
                        },
                    );
                }
                if let (true, Some(taken)) = (meter > 0.0, taken) {
                    p.rect([end, mid - 3.0, meter, 6.0], theme.line, 0.7, 2.0);
                    p.rect(
                        [
                            end,
                            mid - 3.0,
                            meter * (taken / if peak == 0.0 { 1.0 } else { peak }),
                            6.0,
                        ],
                        theme.accent,
                        0.85,
                        2.0,
                    );
                }
                p.text(
                    width - 6.0,
                    mid,
                    width - 12.0,
                    &cost,
                    Font {
                        weight: 600,
                        anchor: Anchor::Right,
                        ..font(theme.ink)
                    },
                );
            }
        } else {
            // The label floats over the interval: no gutter may shift the shared time cursor.
            let whole = if extent == 0.0 { 1.0 } else { extent };
            let taken = row.num("duration");
            left = width * row.num("x").unwrap_or(0.0) / whole;
            right = width.min(left + (width * taken.unwrap_or(0.0) / whole).max(1.0));
            let label = said("label");
            let status = row
                .get("status")
                .map(Value::text)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let failed = status.contains("error") || status.contains("fail");
            let retry = label
                .to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|word| word == "retry");
            let color = if failed {
                theme.bad
            } else if retry {
                theme.good
            } else {
                theme.accent
            };
            p.rect([left, y + 1.0, right - left, step - 2.0], color, 0.12, 0.0);
            p.rect([left, y + step - 5.0, right - left, 4.0], color, 1.0, 0.0);

            let indent = (row.num("depth").unwrap_or(0.0) * 12.0)
                .min((width / 5.0).floor())
                .min(108.0);
            if indent > 0.0 {
                p.rect([indent - 2.0, y, 1.0, 10.0], theme.ink2, 0.65, 0.0);
                p.rect([indent - 2.0, y + 10.0, 6.0, 1.0], theme.ink2, 0.65, 0.0);
            }
            let state = if failed {
                "ERROR "
            } else if row.flag("orphan") {
                "Missing parent "
            } else {
                ""
            };
            let prefix = held("service")
                .filter(|_| width >= 300.0)
                .map(|service| format!("{service}: "))
                .unwrap_or_default();
            let cost = cost(taken, cost_unit);
            let reserve = if width >= 150.0 {
                len(&cost) as f64 * 7.0 + 14.0
            } else {
                0.0
            };
            let x = 6.0 + indent;
            let fill = if failed || retry { color } else { theme.ink };
            p.text(
                x,
                mid - 2.0,
                width - x - reserve,
                &format!("{state}{prefix}{label}"),
                Font {
                    fill,
                    size: if width < 150.0 { 10.0 } else { 11.0 },
                    weight: if indent > 0.0 { 400 } else { 600 },
                    anchor: Anchor::Left,
                },
            );
            if reserve > 0.0 {
                p.text(
                    width - 6.0,
                    mid - 2.0,
                    reserve,
                    &cost,
                    Font {
                        weight: 500,
                        anchor: Anchor::Right,
                        ..font(theme.ink)
                    },
                );
            }
        }
        let band_top = y.max(0.0);
        let band_end = height.min(y + step);
        if right > left && band_end > band_top {
            p.marks.add(
                Rect::new(left..right, band_top..band_end).shows_path(Some(format!("rows[{i}]"))),
            );
        }
    }
    Ok(Drawing {
        width: size.0,
        height: size.1,
        caption: Some(caption),
        marks: p.marks,
    })
}

/// The severity badge. Returns where the row goes on.
fn level(p: &mut Panel<'_>, row: &Value<'_>, x: f64, y: f64, step: f64) -> f64 {
    let theme = &p.ctx.theme;
    let width = p.width;
    let level = clip(
        &row.get("severity")
            .map_or_else(|| "—".to_owned(), Value::text),
        12,
    )
    .to_uppercase();
    let failed = ["ERROR", "FATAL", "CRIT", "PANIC"]
        .iter()
        .any(|word| level.contains(word));
    let color = if failed {
        theme.bad
    } else if level.contains("WARN") {
        theme.changed
    } else if level == "INFO" {
        theme.accent
    } else {
        theme.ink2
    };
    let badge = if width < 160.0 { 23.0 } else { 46.0 };
    if failed {
        p.rect([0.0, y, width, step - 1.0], theme.bad, 0.05, 0.0);
    }
    p.rect([x, y + 4.0, badge, step - 8.0], color, 0.12, 3.0);
    let label = if badge == 23.0 {
        clip(&level, 3)
    } else {
        &level
    };
    p.text(
        x + badge / 2.0,
        y + step / 2.0,
        badge - 4.0,
        label,
        Font {
            fill: color,
            size: 10.0,
            weight: 600,
            anchor: Anchor::Center,
        },
    );
    x + badge + 9.0
}

/// Nanoseconds since the epoch, or none for a value that is no time a clock can show.
fn epoch(time: &Value<'_>, unit: &str) -> Option<i128> {
    let text = time.text();
    let ns = text.trim().parse::<f64>().ok()? * if nanos(unit) { 1.0 } else { 1e6 };
    if ns.is_nan() || ns.abs() > 8.64e21 {
        return None;
    }
    // A double can carry the last nanosecond into the next millisecond.
    digits(&text)
        .filter(|_| nanos(unit))
        .or(Some(ns.floor() as i128))
}

fn cost(value: Option<f64>, unit: &str) -> String {
    match value {
        None => "—".to_owned(),
        Some(v) if nanos(unit) => duration(v),
        Some(v) => format!("{} {unit}", num(precise(v, 4))).trim().to_owned(),
    }
}
