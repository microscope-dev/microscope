use microscope_visualizer::{
    Color, Context, Drawing, Image, Input, Marks, Pixels, Rect, Result,
    text::round,
    value::{Kind, Value},
};

const MOST_WIDTH: f64 = 1200.0;
const MOST_HEIGHT: f64 = 640.0;
const OUTLINE: f64 = 4.0;
/// Overlay pixels along each side of an outlined pixel.
const MARKS: usize = 4;

struct Bitmap<'a> {
    columns: usize,
    rows: usize,
    format: &'a str,
    rgba: Vec<u8>,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let raw = input.raw();
    let bitmap = bitmap_of(&raw)?;
    let Bitmap { columns, rows, .. } = bitmap;
    let before = ctx
        .previous
        .as_ref()
        .and_then(|old| bitmap_of(&old.raw()).ok())
        .filter(|old| old.columns == columns && old.rows == rows && old.format == bitmap.format);

    let room = ctx.host().width.clamp(160.0, MOST_WIDTH);
    let zoom = (room / columns as f64)
        .min(MOST_HEIGHT / rows as f64)
        .floor()
        .max(1.0);
    let (width, height) = (columns as f64 * zoom, rows as f64 * zoom);
    let whole = Rect::new(0.0..width, 0.0..height);
    let outlined = zoom >= OUTLINE;

    let mut marks = Marks::new();
    let mut caption = vec![
        format!("{columns} × {rows} {}", bitmap.format),
        format!("at {zoom}×"),
    ];
    let changed: Option<Vec<bool>> = before.map(|old| {
        bitmap
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(old.rgba.as_chunks::<4>().0)
            .map(|(a, b)| a != b)
            .collect()
    });
    marks.add(Image::new(whole.clone(), &Pixels::rgba(columns, bitmap.rgba)).tooltip("pixels"));

    if let Some(changed) = changed {
        let changes = changed.iter().filter(|&&c| c).count();
        if changes > 0 {
            let mark = if ctx.theme.dark {
                [255, 170, 102]
            } else {
                [196, 90, 0]
            };
            if outlined {
                marks.add(Image::new(
                    whole.clone(),
                    &Pixels::rgba(columns * MARKS, outline(&changed, columns, rows, mark)),
                ));
            } else {
                let [r, g, b] = mark;
                marks.add(Image::new(
                    whole.clone(),
                    &Pixels::rgba(
                        columns,
                        changed
                            .iter()
                            .flat_map(|&c| if c { [r, g, b, 96] } else { [0; 4] })
                            .collect::<Vec<u8>>(),
                    ),
                ));
            }
        }
        caption.push(match changes {
            0 => "unchanged since the stop before".to_owned(),
            n => format!(
                "{n} {} changed since the stop before, {}",
                if n == 1 { "pixel" } else { "pixels" },
                if outlined { "outlined" } else { "tinted" }
            ),
        });
    }
    marks.add(whole.fill(Color::NONE).stroke(ctx.theme.line));
    if width > room {
        caption.push("scaled down to fit".to_owned());
    }
    Ok(Drawing {
        width: (width.ceil() as u32).max(1),
        height: (height.ceil() as u32).max(1),
        caption: Some(caption.join(", ")),
        marks,
    })
}

fn bitmap_of<'a>(input: &Value<'a>) -> Result<Bitmap<'a>> {
    let source = input
        .get("pixels")
        .or_else(|| input.get("values"))
        .ok_or("bitmap takes `pixels`, bytes or numbers row by row, and `columns`")?;
    let format = input
        .choice("format", &["gray8", "rgba8", "rgb565", "bits"])?
        .unwrap_or("gray8");
    let per = match format {
        "gray8" => 1,
        "rgb565" => 2,
        "rgba8" => 4,
        _ => 0,
    };

    let nested = match source {
        Value::List(rows) if !rows.is_empty() && rows.iter().all(|row| row.count().is_some()) => {
            Some(rows)
        }
        _ => None,
    };
    let (bytes, columns) = if let Some(lines) = nested {
        let lines = lines.iter().map(byte_row).collect::<Result<Vec<_>>>()?;
        let width = lines[0].len();
        if let Some((r, row)) = lines.iter().enumerate().find(|(_, row)| row.len() != width) {
            return Err(format!(
                "row {r} holds {}, and row 0 holds {width}",
                row.len()
            ));
        }
        if per > 0 && width % per != 0 {
            return Err(format!(
                "a row of {width} bytes is not whole {format} pixels"
            ));
        }
        (lines.concat(), width.checked_div(per).unwrap_or(width * 8))
    } else {
        let wrong = "`columns` must be a positive whole number";
        (
            byte_row(source)?,
            input
                .whole_in("columns", 1.0..=f64::MAX, wrong)?
                .ok_or(wrong)?,
        )
    };

    let stride = if per == 0 {
        columns.div_ceil(8)
    } else {
        columns * per
    };
    if stride == 0 || bytes.len() % stride != 0 {
        return Err(format!(
            "{} bytes are not whole rows of {columns} {format} pixels, {stride} bytes each",
            bytes.len()
        ));
    }
    let rows = bytes.len() / stride;
    if rows == 0 {
        return Err("the image has no rows".to_owned());
    }

    let gray = |v: u8| [v, v, v, 255];
    let widen = |v: u16, most: u16| round(f64::from(v & most) * 255.0 / f64::from(most)) as u8;
    let rgba = bytes
        .chunks_exact(stride)
        .flat_map(|row| {
            (0..columns).flat_map(move |c| match per {
                1 => gray(row[c]),
                4 => [row[c * 4], row[c * 4 + 1], row[c * 4 + 2], row[c * 4 + 3]],
                2 => {
                    let v = u16::from_le_bytes([row[c * 2], row[c * 2 + 1]]);
                    [widen(v >> 11, 31), widen(v >> 5, 63), widen(v, 31), 255]
                }
                _ => gray(if row[c / 8] >> (7 - c % 8) & 1 == 1 {
                    0
                } else {
                    255
                }),
            })
        })
        .collect();
    Ok(Bitmap {
        columns,
        rows,
        format,
        rgba,
    })
}

fn byte_row(value: &Value<'_>) -> Result<Vec<u8>> {
    if let Value::Array(a) = value
        && matches!(a.kind, Kind::U8 | Kind::U8Clamped | Kind::I8)
    {
        return Ok(a.bytes.to_vec());
    }
    value
        .items()
        .ok_or("`pixels` must be bytes or numbers")?
        .iter()
        .enumerate()
        .map(|(i, item)| {
            item.number()
                .filter(|v| v.fract() == 0.0 && (0.0..=255.0).contains(v))
                .map(|v| v as u8)
                .ok_or_else(|| format!("`pixels`[{i}] is {}, not a byte", item.text()))
        })
        .collect()
}

/// A line along each edge between a changed pixel and an unchanged one.
fn outline(changed: &[bool], columns: usize, rows: usize, [r, g, b]: [u8; 3]) -> Vec<u8> {
    let across = columns * MARKS;
    let mut pixels = vec![0; across * rows * MARKS * 4];
    let mut mark =
        |x: usize, y: usize| pixels[(y * across + x) * 4..][..4].copy_from_slice(&[r, g, b, 255]);
    for y in 0..rows {
        for x in 0..columns {
            if !changed[y * columns + x] {
                continue;
            }
            let left = x == 0 || !changed[y * columns + x - 1];
            let right = x + 1 == columns || !changed[y * columns + x + 1];
            let top = y == 0 || !changed[(y - 1) * columns + x];
            let bottom = y + 1 == rows || !changed[(y + 1) * columns + x];
            for k in 0..MARKS {
                if left {
                    mark(x * MARKS, y * MARKS + k);
                }
                if right {
                    mark(x * MARKS + MARKS - 1, y * MARKS + k);
                }
                if top {
                    mark(x * MARKS + k, y * MARKS);
                }
                if bottom {
                    mark(x * MARKS + k, y * MARKS + MARKS - 1);
                }
            }
        }
    }
    pixels
}
