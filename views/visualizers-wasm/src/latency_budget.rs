use microscope_visualizer::{
    Anchor, Context, Drawing, Input, Rect, Result,
    text::{num, precise},
    time::{iso, nanos},
    value::Value,
};

use crate::chart::{Panel, unit};

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let mut p = Panel::new(ctx, &raw)?;
    let (width, height) = (p.width, p.height);
    let above = input
        .get("options")
        .and_then(|options| options.raw().num("above"))
        .ok_or("no budget")?;
    let rows: Vec<(f64, Option<f64>, Input<'_>)> = input
        .get("rows")
        .into_iter()
        .flat_map(|rows| rows.each().collect::<Vec<_>>())
        .map(|row| {
            let r = row.raw();
            (r.num("x").unwrap_or(0.0), r.num("value"), row)
        })
        .collect();

    if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("Return one latency per timestamp".to_owned());
    }
    let values = || rows.iter().filter_map(|row| row.1);
    if values().any(|v| v < 0.0) {
        return Err("Latency must be non-negative".to_owned());
    }
    let Some(peak) = values().reduce(f64::max) else {
        p.mono(
            [width / 2.0, height / 2.0],
            "No latency data",
            11.0,
            Anchor::Center,
            theme.ink2,
        );
        return Ok(p.finish("No latency data"));
    };

    let stride = if rows.len() == 1 {
        1.0
    } else {
        rows.windows(2)
            .map(|pair| pair[1].0 - pair[0].0)
            .fold(f64::INFINITY, f64::min)
    };
    let duration = raw.num("extent").unwrap_or(0.0) + stride;
    let time_unit = unit(&raw, "time");
    let first = rows[0].2.get("time").map(|t| t.raw());
    let (from, to) = p.shows_time(
        first.as_ref().unwrap_or(&Value::Null),
        0.0,
        duration,
        time_unit,
    );

    let axes = height >= 120.0 && width >= 225.0;
    let bottom = if axes { height - 24.0 } else { height };
    let space = bottom - if axes { 30.0 } else { height * 0.1 };
    let y = |value: f64| bottom - space * (value / above.max(peak));
    let limit = y(above);
    let w = width * stride / duration;
    let gap = f64::min(6.0, w * 0.2);
    for (at, value, row) in &rows {
        let Some(value) = *value else { continue };
        let x = width * at / duration;
        let top = y(value);
        let bar = x + gap / 2.0..x + gap / 2.0 + (w - gap);
        if value > 0.0 {
            p.marks.add(
                Rect::new(bar.clone(), limit.max(top)..bottom)
                    .fill(theme.accent)
                    .opacity(0.8),
            );
        }
        if value > above {
            p.marks.add(Rect::new(bar, top..limit).fill(theme.bad));
        }
        let column = x..width.min(width * (at + stride) / duration);
        p.marks.add(Rect::new(column, 0.0..height).shows(row));
    }

    let mut x = 0.0;
    while x < width {
        p.marks
            .add(Rect::new(x..width.min(x + 5.0), limit..limit + 1.0).fill(theme.ink));
        x += 8.0;
    }
    if axes {
        p.mono(
            [1.0, 10.0],
            &format!("Budget {} ms", num(above)),
            11.0,
            Anchor::Left,
            theme.ink2,
        );
        p.mono(
            [width - 1.0, 10.0],
            &format!("Peak {} ms", num(precise(peak, 5))),
            11.0,
            Anchor::Right,
            theme.ink2,
        );
        let ns = duration * if nanos(time_unit) { 1.0 } else { 1e6 };
        let clock = |at: i128| {
            iso(ctx.zones().wall(at) / 1_000_000)
                [if ns >= 86400e9 { 0 } else { 11 }..if ns < 1e9 { 23 } else { 19 }]
                .to_owned()
        };
        let start = format!("{} {}", clock(from), ctx.zones().name(from));
        p.mono([1.0, height - 10.0], &start, 11.0, Anchor::Left, theme.ink2);
        p.mono(
            [width - 1.0, height - 10.0],
            &clock(to),
            11.0,
            Anchor::Right,
            theme.ink2,
        );
    }
    let over = values().filter(|v| *v > above).count();
    Ok(p.finish(format!("{over} over {} ms", num(above))))
}
