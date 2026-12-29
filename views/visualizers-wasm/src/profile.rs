//! Flame, differential, tree, functions and comparison panels.

use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Image, Input, Marks, Pixels, Rect, Result, Text,
    text::{
        clip, commas, duration_scale_ns, fixed, format_unit_value, is_bytes_unit, len, num,
        precise, round,
    },
    value::{Column, Value},
};

struct Row<'a> {
    name: &'a str,
    x: f64,
    y: f64,
    end: f64,
    depth: f64,
    own: f64,
    inclusive: f64,
    baseline: f64,
}

struct Panel<'a> {
    width: f64,
    height: f64,
    marks: Marks,
    ctx: &'a Context<'a>,
    step: f64,
    unit: &'a str,
}

impl Panel<'_> {
    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64, fill: Color, opacity: f64) {
        if w > 0.0 && h >= 0.0 {
            self.marks
                .add(Rect::new(x..x + w, y..y + h).fill(fill).opacity(opacity));
        }
    }

    fn text(&mut self, x: f64, y: f64, label: &str, anchor: Anchor, fill: Color) {
        if !label.is_empty() {
            self.marks.add(
                Text::new([x, y + self.step / 2.0], label)
                    .size(11.0)
                    .mono()
                    .anchor(anchor)
                    .fill(fill),
            );
        }
    }

    fn hit(&mut self, y: f64, left: f64, right: f64, row: usize) {
        let (top, end) = (y.max(0.0), (y + self.step).min(self.height));
        if right > left && end > top {
            self.marks
                .add(Rect::new(left..right, top..end).shows_path(Some(format!("rows[{row}]"))));
        }
    }

    fn delta(&self, delta: f64) -> Color {
        let t = &self.ctx.theme;
        if delta > 0.0 {
            t.bad
        } else if delta < 0.0 {
            t.good
        } else {
            t.ink2
        }
    }

    fn value(&self, n: f64) -> String {
        format_unit_value(n, self.unit).unwrap_or_else(|| count(n))
    }

    fn with_unit(&self, n: f64) -> String {
        if duration_scale_ns(self.unit).is_some()
            || is_bytes_unit(self.unit)
            || self.unit.is_empty()
        {
            self.value(n)
        } else {
            format!("{} {}", self.value(n), self.unit)
        }
    }

    fn signed(&self, n: f64) -> String {
        format!("{}{}", if n > 0.0 { "+" } else { "" }, self.value(n))
    }
}

fn extract_rows<'a>(raw: &Value<'a>) -> Vec<Row<'a>> {
    match raw.get("rows") {
        Some(Value::Table(table)) => {
            let (c_name, c_x, c_y, c_end, c_depth, c_own, c_incl, c_base) = (
                table.column("name"),
                table.column("x"),
                table.column("y"),
                table.column("end"),
                table.column("depth"),
                table.column("self"),
                table.column("inclusive"),
                table.column("baseline"),
            );
            let num_at = |col: Option<&Column<'a>>, i: usize| {
                col.and_then(|c| c.data.cell(i).number()).unwrap_or(0.0)
            };
            (0..table.row_count)
                .map(|i| Row {
                    name: c_name
                        .and_then(|c| match c.data.cell(i) {
                            Value::Str(s) => Some(s),
                            _ => None,
                        })
                        .unwrap_or(""),
                    x: num_at(c_x, i),
                    y: num_at(c_y, i),
                    end: num_at(c_end, i),
                    depth: num_at(c_depth, i),
                    own: num_at(c_own, i),
                    inclusive: num_at(c_incl, i),
                    baseline: num_at(c_base, i),
                })
                .collect()
        }
        Some(Value::List(list)) => list
            .iter()
            .map(|row| {
                let n = |name: &str| row.num(name).unwrap_or(0.0);
                Row {
                    name: row.str("name").unwrap_or(""),
                    x: n("x"),
                    y: n("y"),
                    end: n("end"),
                    depth: n("depth"),
                    own: n("self"),
                    inclusive: n("inclusive"),
                    baseline: n("baseline"),
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let raw = input.raw();
    let size = (
        ctx.width,
        raw.num("height").ok_or("no height")?.round() as u32,
    );
    let (width, height) = (f64::from(size.0), f64::from(size.1));
    let unit = raw
        .get("units")
        .and_then(|units| units.str("value"))
        .unwrap_or("");
    let mut p = Panel {
        width,
        height,
        marks: Marks::new(),
        ctx,
        step: raw.num("step").unwrap_or(18.0),
        unit,
    };
    let rows = extract_rows(&raw);
    let whole = |name: &str| {
        raw.get("profile")
            .and_then(|profile| profile.num(name))
            .unwrap_or(0.0)
    };
    let (total, baseline) = (whole("current"), whole("baseline"));
    let projection = raw.str("projection").unwrap_or("");
    let current = p.with_unit(total);
    let change = format!("Inclusive Δ: {} → {current}", p.with_unit(baseline));

    let caption = match projection {
        _ if rows.is_empty() => {
            p.text(
                6.0,
                (height - p.step) / 2.0,
                "No data",
                Anchor::Left,
                ctx.theme.ink2,
            );
            "No data".to_owned()
        }
        "flame" | "differential" => {
            let diff = projection == "differential";
            flame(&mut p, &rows, total, diff);
            if diff {
                change
            } else {
                format!("Inclusive: {current}")
            }
        }
        _ => {
            let compare = projection == "comparison";
            table(&mut p, &rows, &raw, total, compare, projection == "tree");
            if compare {
                change
            } else {
                format!("Self / inclusive: {current}")
            }
        }
    };
    Ok(Drawing {
        width: size.0,
        height: size.1,
        caption: Some(caption),
        marks: p.marks,
    })
}

fn flame(p: &mut Panel<'_>, rows: &[Row<'_>], total: f64, diff: bool) {
    let theme = &p.ctx.theme;
    let series = theme.series_palette();
    let columns = p.width.ceil() as usize;
    let lines = p.height.min(rows[rows.len() - 1].y + p.step).ceil() as usize;
    // Fill whole runs of pixels instead of shipping thousands of tiny shapes.
    let mut raster =
        (rows.len() > 1000 && columns > 0 && lines > 0 && columns * lines <= 16 * 1024 * 1024)
            .then(|| vec![0u8; columns * lines * 4]);
    let mut labels = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let &Row {
            name,
            x,
            y,
            end,
            inclusive,
            baseline,
            ..
        } = row;
        let delta = if diff { inclusive - baseline } else { 0.0 };
        let fill = if diff {
            p.delta(delta)
        } else if series.is_empty() {
            theme.accent
        } else {
            series[hue(name, series.len())]
        };
        let opacity = match (diff, delta == 0.0) {
            (false, _) => 0.45,
            (_, true) => 0.12,
            _ => 0.22 + 0.23 * delta.abs() / inclusive.max(baseline),
        };
        let w = end - x;
        let right = if w >= 3.0 { end - 1.0 } else { end };
        if let Some(raster) = &mut raster {
            let [r, g, b] = fill.channels();
            let paint = [r, g, b, round(opacity * 255.0) as u8];
            for line in
                round(y).max(0.0) as usize..(round(y + p.step - 1.0).max(0.0) as usize).min(lines)
            {
                let x0 = (x.max(0.0) as usize).min(columns);
                let x1 = (right.max(0.0) as usize).min(columns);
                if x1 > x0 {
                    let run = (line * columns + x0) * 4..(line * columns + x1) * 4;
                    raster[run]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .for_each(|pixel| *pixel = paint);
                }
            }
        } else {
            p.rect(x, y, right - x, p.step - 1.0, fill, opacity);
        }
        p.hit(y, x, end, i);
        if w < 25.0 {
            continue;
        }

        let mut detail = String::new();
        if w >= 72.0 {
            let cost = if diff {
                p.signed(delta)
            } else {
                percent(inclusive, total)
            };
            let full = if diff {
                format!("{} → {}  {cost}", p.value(baseline), p.value(inclusive))
            } else {
                format!(
                    "{} self  {} incl  {cost}",
                    p.value(row.own),
                    p.value(inclusive)
                )
            };
            let room = ((w - 19.0) / 7.0).floor() as usize;
            if room >= len(&full) + len(name).min(12) {
                detail = full;
            } else if room >= len(&cost) + len(name).min(5) {
                detail = cost;
            }
        }
        let taken = if detail.is_empty() {
            0.0
        } else {
            8.0 + len(&detail) as f64 * 7.0
        };
        let name = fit(name, w - 11.0 - taken);
        if raster.is_some() {
            labels.push((x, y, end, name, detail));
        } else {
            p.text(x + 5.0, y, &name, Anchor::Left, theme.ink);
            p.text(end - 6.0, y, &detail, Anchor::Right, theme.ink);
        }
    }
    if let Some(pixels) = raster {
        let grid = Pixels::rgba(columns, pixels);
        p.marks.add(Image::new(
            Rect::new(0.0..columns as f64, 0.0..lines as f64),
            &grid,
        ));
        for (x, y, end, name, detail) in labels {
            p.text(x + 5.0, y, &name, Anchor::Left, theme.ink);
            p.text(end - 6.0, y, &detail, Anchor::Right, theme.ink);
        }
    }
}

fn table(
    p: &mut Panel<'_>,
    rows: &[Row<'_>],
    input: &Value<'_>,
    total: f64,
    compare: bool,
    tree: bool,
) {
    let theme = &p.ctx.theme;
    let heat = theme.heat_palette();
    let (width, step) = (p.width, p.step);
    let measure = |n: f64| {
        if width >= 400.0 {
            format!("{} {}", p.value(n), percent(n, total))
        } else {
            p.value(n)
        }
    };
    let pairs: Vec<[String; 2]> = rows
        .iter()
        .map(|r| {
            if compare {
                [
                    format!("{} → {}", p.value(r.baseline), p.value(r.inclusive)),
                    p.signed(r.inclusive - r.baseline),
                ]
            } else {
                [
                    format!("{} self", measure(r.own)),
                    format!("{} incl", measure(r.inclusive)),
                ]
            }
        })
        .collect();
    let [first, last] = [0, 1]
        .map(|i| pairs.iter().map(|pair| len(&pair[i])).max().unwrap_or(0) as f64 * 7.0 + 12.0);
    let both = width >= first + last + if compare { 180.0 } else { 140.0 };
    let primary = usize::from(tree || compare);
    let single = [first, last][primary];
    let reserve = if both {
        first + last
    } else if single + 80.0 <= width {
        single
    } else {
        0.0
    };
    let plot = width - reserve;
    let radius = if compare && plot >= 240.0 {
        ((plot - 180.0) / 2.0).floor().min(48.0)
    } else {
        0.0
    };
    let names = plot - radius * 2.0;
    let or_one = |v: f64| if v == 0.0 { 1.0 } else { v };
    let (top, peak) = (
        input.num("top").unwrap_or(0.0),
        or_one(input.num("peakDelta").unwrap_or(0.0)),
    );

    for (i, r) in rows.iter().enumerate() {
        let y = top + i as f64 * step;
        let delta = if compare {
            r.inclusive - r.baseline
        } else {
            0.0
        };
        let mut x = 5.0;
        if compare {
            let span = if radius == 0.0 { names / 2.0 } else { radius };
            let center = plot - span;
            let length = span * delta / peak;
            p.rect(
                center + length.min(0.0),
                y + 5.0,
                length.abs(),
                step - 10.0,
                p.delta(delta),
                if radius == 0.0 { 0.2 } else { 0.8 },
            );
            p.rect(
                center,
                y,
                1.0,
                step,
                theme.ink2,
                if radius == 0.0 { 0.16 } else { 0.5 },
            );
        } else {
            p.rect(
                0.0,
                y + 1.0,
                plot * (r.inclusive / or_one(total)),
                step - 2.0,
                heat.first().copied().unwrap_or(theme.accent),
                1.0,
            );
            p.rect(
                0.0,
                y + 1.0,
                plot * (r.own / or_one(total)),
                step - 2.0,
                heat.get(1).copied().unwrap_or(theme.accent),
                1.0,
            );
            if tree && r.depth > 0.0 {
                x += (r.depth * 12.0).min((names / 3.0).floor());
                p.rect(x - 9.0, y, 1.0, step / 2.0, theme.ink2, 0.65);
                p.rect(x - 9.0, y + step / 2.0, 6.0, 1.0, theme.ink2, 0.65);
            }
        }
        p.rect(plot, y + step - 1.0, reserve, 1.0, theme.line, 0.6);
        p.text(x, y, &fit(r.name, names - x - 4.0), Anchor::Left, theme.ink);
        if both {
            p.text(
                width - last - 5.0,
                y,
                &pairs[i][0],
                Anchor::Right,
                if compare || tree {
                    theme.ink2
                } else {
                    theme.ink
                },
            );
        }
        if reserve > 0.0 {
            let fill = if compare {
                p.delta(delta)
            } else if both && !tree {
                theme.ink2
            } else {
                theme.ink
            };
            p.text(
                width - 5.0,
                y,
                &pairs[i][if both { 1 } else { primary }],
                Anchor::Right,
                fill,
            );
        }
        p.hit(y, 0.0, width, i);
    }
}

fn percent(part: f64, whole: f64) -> String {
    if whole == 0.0 {
        return "—".to_owned();
    }
    match part / whole * 100.0 {
        p if p > 0.0 && p < 0.1 => "<0.1%".to_owned(),
        p if p > 99.9 && p < 100.0 => ">99.9%".to_owned(),
        p => format!("{}%", num(fixed(p, 1).parse().unwrap_or(p))),
    }
}

fn count(n: f64) -> String {
    if !n.is_finite() {
        "—".to_owned()
    } else if n.fract() == 0.0 || n.abs() >= 1000.0 {
        commas(&num(round(n)))
    } else {
        num(precise(n, 3))
    }
}

/// A frame keeps its color across zoom levels and changes in sibling order.
fn hue(name: &str, count: usize) -> usize {
    let hash = name
        .chars()
        .fold(0u32, |hash, c| hash.wrapping_mul(31).wrapping_add(c.into()));
    (hash ^ hash >> 16) as usize % count
}

/// Drops arguments, template parameters, return types and leading namespaces before cutting a name short.
fn fit(name: &str, space: f64) -> String {
    let n = (space / 7.0).floor().min(1024.0);
    if n < 2.0 {
        return String::new();
    }
    let n = n as usize;
    if len(name) <= n {
        return name.to_owned();
    }
    let mut s = without_arguments(name).to_owned();
    if len(&s) <= n {
        return s;
    }
    let plain = without_templates(&s)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !plain.is_empty() {
        s = plain;
    }
    if len(&s) <= n {
        return s;
    }
    if let Some((_, qualified)) = s
        .rsplit_once(' ')
        .filter(|(before, after)| !before.is_empty() && after.contains("::"))
    {
        s = qualified.to_owned();
    }
    if len(&s) <= n {
        return s;
    }
    if !s.contains("::") && !s.starts_with(['<', '[']) {
        for shorter in shorter_go_names(&s) {
            s = shorter;
            if len(&s) <= n {
                return s;
            }
        }
    }
    if s.contains("::") {
        let parts: Vec<&str> = s.split("::").filter(|part| !part.is_empty()).collect();
        let shorter: Vec<String> = (1..parts.len())
            .map(|start| parts[start..].join("::"))
            .collect();
        if let Some(found) = shorter.iter().find(|name| len(name) <= n) {
            return found.clone();
        }
        if let Some(last) = shorter.last() {
            s = last.clone();
        }
    }
    if len(&s) <= n {
        s
    } else {
        format!("{}…", clip(&s, n - 1))
    }
}

/// `github.com/user/repo/pkg.(*T[K]).Method` says the most at its end: drops
/// the type arguments, then the path, then the package.
fn shorter_go_names(name: &str) -> [String; 3] {
    let mut depth = 0;
    let plain = name
        .chars()
        .filter(|c| {
            depth += i32::from(*c == '[');
            let outside = depth == 0;
            depth -= i32::from(*c == ']');
            outside
        })
        .collect::<String>();
    let within = plain.rsplit('/').next().unwrap_or_default().to_owned();
    let method = match within.split_once('.') {
        Some((_, method)) if !method.is_empty() => method.to_owned(),
        _ => within.clone(),
    };
    [plain, within, method]
}

fn without_arguments(text: &str) -> &str {
    let mut trimmed = text.trim_end();
    let mut rest = trimmed;
    // `f(int) const noexcept` ends at its `)`.
    while let Some(shorter) = ["const", "noexcept", "override", "final"]
        .iter()
        .find_map(|word| rest.strip_suffix(word))
        .filter(|s| s.ends_with(char::is_whitespace))
    {
        rest = shorter.trim_end();
        if rest.ends_with(')') {
            trimmed = rest;
            break;
        }
    }
    if !trimmed.ends_with(')') {
        return text;
    }
    let mut depth = 0;
    for (i, c) in trimmed.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => depth -= 1,
            _ => continue,
        }
        if depth == 0 {
            let head = trimmed[..i].trim_end();
            return if head.is_empty() { text } else { head };
        }
    }
    text
}

fn without_templates(text: &str) -> String {
    if !text.contains('<') || !text.contains('>') {
        return text.to_owned();
    }
    // In Rust's `<Timer as Future>::poll`, the type says the most.
    let (rest, mut in_type) = text
        .strip_prefix('<')
        .map_or((text, false), |rest| (rest, true));
    let (mut out, mut depth) = (String::new(), 0);
    for c in rest.chars() {
        match c {
            '<' => depth += 1,
            '>' if depth > 0 => depth -= 1,
            '>' if in_type => {
                in_type = false;
                out.truncate(out.find(" as ").unwrap_or(out.len()));
            }
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    if depth == 0 {
        out.trim_end_matches("::").to_owned()
    } else {
        text.to_owned()
    }
}
