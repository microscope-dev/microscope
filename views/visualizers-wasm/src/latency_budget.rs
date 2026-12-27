use microscope_visualizer::{
    Anchor, Context, Drawing, Input, Marks, Rect, Result, Text,
    text::{num, precise},
    time::{edges, iso, nanos},
    value::Value,
};

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let size = (ctx.width, raw.num("height").ok_or("no height")? as u32);
    let (width, height) = (f64::from(size.0), f64::from(size.1));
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
    let drawing = |caption: String, marks: Marks| Drawing {
        width: size.0,
        height: size.1,
        caption: Some(caption),
        marks,
    };
    let mut marks = Marks::new();
    let label = |text: String, anchor: Anchor, x: f64, y: f64| {
        Text::new([x, y], text)
            .anchor(anchor)
            .mono()
            .size(11.0)
            .fill(theme.ink2)
    };
    let Some(peak) = values().reduce(f64::max) else {
        let caption = "No latency data".to_owned();
        marks.add(label(
            caption.clone(),
            Anchor::Center,
            width / 2.0,
            height / 2.0,
        ));
        return Ok(drawing(caption, marks));
    };

    let stride = if rows.len() == 1 {
        1.0
    } else {
        rows.windows(2)
            .map(|pair| pair[1].0 - pair[0].0)
            .fold(f64::INFINITY, f64::min)
    };
    let duration = raw.num("extent").unwrap_or(0.0) + stride;
    let unit = raw
        .get("units")
        .and_then(|units| units.str("time"))
        .unwrap_or("");
    let first = rows[0].2.get("time").map(|t| t.raw());
    let (from, to) = edges(first.as_ref().unwrap_or(&Value::Null), 0.0, duration, unit);
    if to > from {
        marks.add(Rect::new(0.0..width, 0.0..height).shows_time(from..to));
    }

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
            marks.add(
                Rect::new(bar.clone(), limit.max(top)..bottom)
                    .fill(theme.accent)
                    .opacity(0.8),
            );
        }
        if value > above {
            marks.add(Rect::new(bar, top..limit).fill(theme.bad));
        }
        let column = x..width.min(width * (at + stride) / duration);
        marks.add(Rect::new(column, 0.0..height).shows(row));
    }

    let mut x = 0.0;
    while x < width {
        marks.add(Rect::new(x..width.min(x + 5.0), limit..limit + 1.0).fill(theme.ink));
        x += 8.0;
    }
    if axes {
        marks.add(label(
            format!("Budget {} ms", num(above)),
            Anchor::Left,
            1.0,
            10.0,
        ));
        marks.add(label(
            format!("Peak {} ms", num(precise(peak, 5))),
            Anchor::Right,
            width - 1.0,
            10.0,
        ));
        let ns = duration * if nanos(unit) { 1.0 } else { 1e6 };
        let clock = |at: i128| {
            iso(ctx.zones().wall(at) / 1_000_000)
                [if ns >= 86400e9 { 0 } else { 11 }..if ns < 1e9 { 23 } else { 19 }]
                .to_owned()
        };
        let start = format!("{} {}", clock(from), ctx.zones().name(from));
        marks.add(label(start, Anchor::Left, 1.0, height - 10.0));
        marks.add(label(clock(to), Anchor::Right, width - 1.0, height - 10.0));
    }
    let over = values().filter(|v| *v > above).count();
    let caption = format!("{over} over {} ms", num(above));
    Ok(drawing(caption, marks))
}
