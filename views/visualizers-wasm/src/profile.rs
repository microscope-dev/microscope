//! Flame, differential, tree, functions and comparison panels.

use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Image, Input, Pixels, Rect, Result,
    text::{
        clip, commas, duration_scale_ns, format_unit_value, is_bytes_unit, len, num, precise, round,
    },
    value::Value,
};

use crate::chart::{Panel, col_num, delta_color, or_one, palette_color, percent_1dp, unit};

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

struct ProfilePanel<'a> {
    panel: Panel,
    ctx: &'a Context<'a>,
    step: f64,
    unit: &'a str,
}

impl ProfilePanel<'_> {
    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64, fill: Color, opacity: f64) {
        self.panel.rounded_rect([x, y, w, h], fill, opacity, 0.0);
    }

    fn text(&mut self, x: f64, y: f64, label: &str, anchor: Anchor, fill: Color) {
        self.panel
            .mono([x, y + self.step / 2.0], label, 11.0, anchor, fill);
    }

    fn hit(&mut self, y: f64, left: f64, right: f64, row: usize) {
        self.panel.row_hit(y, self.step, left, right, row);
    }

    fn delta(&self, delta: f64) -> Color {
        delta_color(&self.ctx.theme, delta)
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
            let num_at = |col, i| col_num(col, i).unwrap_or(0.0);
            (0..table.row_count)
                .map(|i| Row {
                    name: c_name.and_then(|c| c.data.str_at(i)).unwrap_or(""),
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
    let panel = Panel::new(ctx, &raw)?;
    let height = panel.height;
    let mut p = ProfilePanel {
        panel,
        ctx,
        step: raw.num("step").unwrap_or(18.0),
        unit: unit(&raw, "value"),
    };
    let whole = |name: &str| {
        raw.get("profile")
            .and_then(|profile| profile.num(name))
            .unwrap_or(0.0)
    };
    let (total, baseline) = (whole("current"), whole("baseline"));
    let projection = raw.str("projection").unwrap_or("");
    let current = p.with_unit(total);
    let change = format!("Inclusive Δ: {} → {current}", p.with_unit(baseline));

    let row_count = match raw.get("rows") {
        Some(Value::Table(t)) => t.row_count,
        Some(Value::List(l)) => l.len(),
        _ => 0,
    };

    let caption = match projection {
        _ if row_count == 0 => {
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
            if let Some(Value::Table(table)) = raw.get("rows") {
                flame_table(&mut p, table, total, diff);
            } else {
                let rows = extract_rows(&raw);
                flame(&mut p, &rows, total, diff);
            }
            if diff {
                change
            } else {
                format!("Inclusive: {current}")
            }
        }
        _ => {
            let rows = extract_rows(&raw);
            let compare = projection == "comparison";
            table(&mut p, &rows, &raw, total, compare, projection == "tree");
            if compare {
                change
            } else {
                format!("Self / inclusive: {current}")
            }
        }
    };
    Ok(p.panel.finish(caption))
}

fn flame_table(
    p: &mut ProfilePanel<'_>,
    table: &microscope_visualizer::value::Table<'_>,
    total: f64,
    diff: bool,
) {
    let row_count = table.row_count;
    let c_name = table.column("name");
    let c_x = table.column("x");
    let c_y = table.column("y");
    let c_end = table.column("end");
    let c_own = table.column("self");
    let c_incl = table.column("inclusive");
    let c_base = diff.then(|| table.column("baseline")).flatten();

    let theme = &p.ctx.theme;
    let palette = theme.series_palette();
    let columns = p.panel.width.ceil() as usize;
    let last_y = col_num(c_y, row_count - 1).unwrap_or(0.0);
    let lines = p.panel.height.min(last_y + p.step).ceil() as usize;
    let use_raster =
        row_count > 1000 && columns > 0 && lines > 0 && columns * lines <= 16 * 1024 * 1024;
    let mut raster = use_raster.then(|| vec![0u8; columns * lines * 4]);
    p.panel.marks.reserve(if use_raster {
        row_count + 64
    } else {
        row_count * 2 + 64
    });

    let mut band_ranges: Vec<(usize, usize)> = Vec::new();
    let mut bands_disjoint = true;
    let mut labels = Vec::new();

    for i in 0..row_count {
        let name = c_name.and_then(|c| c.data.str_at(i)).unwrap_or("");
        let x = col_num(c_x, i).unwrap_or(0.0);
        let y = col_num(c_y, i).unwrap_or(0.0);
        let end = col_num(c_end, i).unwrap_or(0.0);
        let w = end - x;
        let (inclusive, baseline) = if diff || w >= 72.0 {
            (
                col_num(c_incl, i).unwrap_or(0.0),
                if diff {
                    col_num(c_base, i).unwrap_or(0.0)
                } else {
                    0.0
                },
            )
        } else {
            (0.0, 0.0)
        };
        let delta = if diff { inclusive - baseline } else { 0.0 };
        let fill = if diff {
            p.delta(delta)
        } else if palette.is_empty() {
            theme.accent
        } else {
            palette[hue(name) % palette.len()]
        };
        let opacity = match (diff, delta == 0.0) {
            (false, _) => 0.45,
            (_, true) => 0.12,
            _ => 0.22 + 0.23 * delta.abs() / inclusive.max(baseline),
        };
        let right = if w >= 3.0 { end - 1.0 } else { end };
        if let Some(raster) = &mut raster {
            let x0 = (x.max(0.0) as usize).min(columns);
            let x1 = (right.max(0.0) as usize).min(columns);
            let y0 = (round(y).max(0.0) as usize).min(lines);
            let y1 = (round(y + p.step - 1.0).max(0.0) as usize).min(lines);
            if x1 > x0 && y1 > y0 {
                let [r, g, b] = fill.channels();
                let paint = [r, g, b, round(opacity * 255.0) as u8];
                let span_bytes = (x1 - x0) * 4;
                let first_start = (y0 * columns + x0) * 4;
                if bands_disjoint && !band_ranges.contains(&(y0, y1)) {
                    if band_ranges.iter().any(|&(a, b)| y0 < b && a < y1) {
                        let row_bytes = columns * 4;
                        for &(by0, by1) in &band_ranges {
                            let src = by0 * row_bytes;
                            for line in (by0 + 1)..by1 {
                                raster.copy_within(src..src + row_bytes, line * row_bytes);
                            }
                        }
                        band_ranges.clear();
                        bands_disjoint = false;
                    } else {
                        band_ranges.push((y0, y1));
                    }
                }
                raster[first_start..first_start + 4].copy_from_slice(&paint);
                let mut filled = 4usize;
                while filled < span_bytes {
                    let chunk = filled.min(span_bytes - filled);
                    raster.copy_within(first_start..first_start + chunk, first_start + filled);
                    filled += chunk;
                }
                if !bands_disjoint {
                    for line in (y0 + 1)..y1 {
                        let dst_start = (line * columns + x0) * 4;
                        raster.copy_within(first_start..first_start + span_bytes, dst_start);
                    }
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
            let own = col_num(c_own, i).unwrap_or(0.0);
            let cost = if diff {
                p.signed(delta)
            } else {
                percent_1dp(inclusive, total)
            };
            let full = if diff {
                format!("{} → {}  {cost}", p.value(baseline), p.value(inclusive))
            } else {
                format!("{} self  {} incl  {cost}", p.value(own), p.value(inclusive))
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
    if let Some(mut pixels) = raster {
        if bands_disjoint {
            let row_bytes = columns * 4;
            for &(by0, by1) in &band_ranges {
                let src = by0 * row_bytes;
                for line in (by0 + 1)..by1 {
                    pixels.copy_within(src..src + row_bytes, line * row_bytes);
                }
            }
        }
        let grid = Pixels::rgba(columns, pixels);
        p.panel.marks.add(Image::new(
            Rect::new(0.0..columns as f64, 0.0..lines as f64),
            &grid,
        ));
        for (x, y, end, name, detail) in labels {
            p.text(x + 5.0, y, &name, Anchor::Left, theme.ink);
            p.text(end - 6.0, y, &detail, Anchor::Right, theme.ink);
        }
    }
}

fn flame(p: &mut ProfilePanel<'_>, rows: &[Row<'_>], total: f64, diff: bool) {
    let theme = &p.ctx.theme;
    let columns = p.panel.width.ceil() as usize;
    let lines = p.panel.height.min(rows[rows.len() - 1].y + p.step).ceil() as usize;
    // Fill whole runs of pixels instead of shipping thousands of tiny shapes.
    let mut raster =
        (rows.len() > 1000 && columns > 0 && lines > 0 && columns * lines <= 16 * 1024 * 1024)
            .then(|| vec![0u8; columns * lines * 4]);
    // Track disjoint horizontal depth bands `(y0, y1)` so we only paint scanline
    // `y0` per bar and replicate the entire finished band once at the end.
    let mut band_ranges: Vec<(usize, usize)> = Vec::new();
    let mut bands_disjoint = true;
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
        } else {
            palette_color(theme, hue(name))
        };
        let opacity = match (diff, delta == 0.0) {
            (false, _) => 0.45,
            (_, true) => 0.12,
            _ => 0.22 + 0.23 * delta.abs() / inclusive.max(baseline),
        };
        let w = end - x;
        let right = if w >= 3.0 { end - 1.0 } else { end };
        if let Some(raster) = &mut raster {
            let x0 = (x.max(0.0) as usize).min(columns);
            let x1 = (right.max(0.0) as usize).min(columns);
            let y0 = (round(y).max(0.0) as usize).min(lines);
            let y1 = (round(y + p.step - 1.0).max(0.0) as usize).min(lines);
            if x1 > x0 && y1 > y0 {
                let [r, g, b] = fill.channels();
                let paint = [r, g, b, round(opacity * 255.0) as u8];
                let span_bytes = (x1 - x0) * 4;
                let first_start = (y0 * columns + x0) * 4;
                if bands_disjoint && !band_ranges.contains(&(y0, y1)) {
                    if band_ranges.iter().any(|&(a, b)| y0 < b && a < y1) {
                        // Flush already-recorded bands before falling back to per-bar copy.
                        let row_bytes = columns * 4;
                        for &(by0, by1) in &band_ranges {
                            let src = by0 * row_bytes;
                            for line in (by0 + 1)..by1 {
                                raster.copy_within(src..src + row_bytes, line * row_bytes);
                            }
                        }
                        band_ranges.clear();
                        bands_disjoint = false;
                    } else {
                        band_ranges.push((y0, y1));
                    }
                }
                // Fill first scanline using doubling `copy_within` (compiles to native Wasm
                // `memory.copy` bulk-memory ops) instead of interpreted pixel loops.
                raster[first_start..first_start + 4].copy_from_slice(&paint);
                let mut filled = 4usize;
                while filled < span_bytes {
                    let chunk = filled.min(span_bytes - filled);
                    raster.copy_within(first_start..first_start + chunk, first_start + filled);
                    filled += chunk;
                }
                if !bands_disjoint {
                    for line in (y0 + 1)..y1 {
                        let dst_start = (line * columns + x0) * 4;
                        raster.copy_within(first_start..first_start + span_bytes, dst_start);
                    }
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
                percent_1dp(inclusive, total)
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
    if let Some(mut pixels) = raster {
        if bands_disjoint {
            let row_bytes = columns * 4;
            for &(by0, by1) in &band_ranges {
                let src = by0 * row_bytes;
                for line in (by0 + 1)..by1 {
                    pixels.copy_within(src..src + row_bytes, line * row_bytes);
                }
            }
        }
        let grid = Pixels::rgba(columns, pixels);
        p.panel.marks.add(Image::new(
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
    p: &mut ProfilePanel<'_>,
    rows: &[Row<'_>],
    input: &Value<'_>,
    total: f64,
    compare: bool,
    tree: bool,
) {
    let theme = &p.ctx.theme;
    let heat = theme.heat_palette();
    let (width, step) = (p.panel.width, p.step);
    let measure = |n: f64| {
        if width >= 400.0 {
            format!("{} {}", p.value(n), percent_1dp(n, total))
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
                p.panel.tree_branch(x - 9.0, y, step / 2.0, 6.0, theme.ink2);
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
fn hue(name: &str) -> usize {
    let hash = if name.is_ascii() {
        name.bytes().fold(0u32, |hash, b| {
            hash.wrapping_mul(31).wrapping_add(u32::from(b))
        })
    } else {
        name.chars()
            .fold(0u32, |hash, c| hash.wrapping_mul(31).wrapping_add(c.into()))
    };
    (hash ^ hash >> 16) as usize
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
