use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Group, Input, Marks, Rect, Result, Stroke, Text,
    text::round,
    value::{Array, Kind, Value},
};

const MOST: usize = 4_096;
const CELL: f64 = 14.0;

struct Words {
    words: Vec<u128>,
    bits: u32,
}

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let theme = &ctx.theme;
    let raw = input.raw();
    let values = raw.get("values").unwrap_or(&Value::Null);
    let Words { words, bits } = words_of(&raw)?;
    if words.len() > MOST {
        return Err(format!(
            "bits draws up to {MOST} integers, and `values` holds {}",
            words.len()
        ));
    }
    let columns = raw
        .whole_in(
            "columns",
            1.0..=f64::from(bits),
            format!("`columns` must be a whole number from 1 to {bits}"),
        )?
        .map_or(bits.min(8), |c| c as u32);
    let origin = raw
        .choice("origin", &["top-left", "bottom-left"])?
        .unwrap_or("top-left");
    let labels: Option<Vec<String>> = match raw.get("labels") {
        Some(Value::Str(one)) => Some(vec![(*one).to_owned()]),
        Some(many) => many.items().map(|items| {
            items
                .iter()
                .map(|item| item.str("name").map_or_else(|| item.text(), str::to_owned))
                .collect()
        }),
        None => None,
    };
    let before = ctx
        .previous
        .as_ref()
        .and_then(|old| words_of(&old.raw()).ok())
        .filter(|old| old.words.len() == words.len() && old.bits == bits);

    let rows = bits.div_ceil(columns);
    let digits = bits.div_ceil(4) as usize;
    let grid_height = f64::from(rows) * CELL;
    let block_width = (f64::from(columns) * CELL).max(16.0 + digits as f64 * 7.2) + 20.0;
    let block_height = grid_height + 38.0;
    let width = round(ctx.host().width.clamp(320.0, 1600.0));
    let across = (((width - 8.0) / block_width).floor() as usize).max(1);
    let single = values.count().is_none();
    let height = 6.0 + words.len().div_ceil(across) as f64 * block_height;

    let mut marks = Marks::new();
    let mut changes = 0;
    for (k, &word) in words.iter().enumerate() {
        let (ox, oy) = (
            8.0 + (k % across) as f64 * block_width,
            6.0 + (k / across) as f64 * block_height,
        );
        let name = labels
            .as_ref()
            .and_then(|l| l.get(k).cloned())
            .unwrap_or_else(|| {
                if single {
                    "value".to_owned()
                } else {
                    format!("[{k}]")
                }
            });

        let mut cells = Marks::new();
        for bit in 0..bits {
            let row = bit / columns;
            let x = f64::from(bit % columns) * CELL;
            let y = f64::from(if origin == "bottom-left" {
                rows - 1 - row
            } else {
                row
            }) * CELL;
            let set = word >> bit & 1;
            cells.add(
                Rect::new(x..x + (CELL - 2.0), y..y + (CELL - 2.0))
                    .rounded(2.0)
                    .fill(if set == 1 {
                        theme.series(0)
                    } else {
                        theme.line
                    })
                    .tooltip(format!("{name} bit {bit}: {set}")),
            );
            if before
                .as_ref()
                .is_some_and(|old| old.words[k] >> bit & 1 != set)
            {
                changes += 1;
                cells.add(
                    Rect::new(
                        x - 0.75..x - 0.75 + (CELL - 0.5),
                        y - 0.75..y - 0.75 + (CELL - 0.5),
                    )
                    .rounded(2.5)
                    .fill(Color::NONE)
                    .stroke(Stroke::new(theme.ink).width(1.5)),
                );
            }
        }

        let hex = format!("0x{word:0digits$x}");
        let raw_text = if single {
            values.text()
        } else {
            values.item(k).map(|v| v.text()).unwrap_or_default()
        };
        let select = ctx.host().path("values").and_then(|path| {
            if !single {
                Some(format!("{path}[{k}]"))
            } else if path.is_empty() {
                None
            } else {
                Some(path.to_owned())
            }
        });
        marks.add(Group::new([ox, oy], cells).shows_path(select));
        marks.add(
            Text::new([ox, oy + grid_height + 12.0], name.clone())
                .anchor(Anchor::BaselineLeft)
                .size(11.0)
                .fill(theme.ink2),
        );
        marks.add(
            Text::new([ox, oy + grid_height + 26.0], hex.clone())
                .anchor(Anchor::BaselineLeft)
                .size(11.0)
                .mono()
                .fill(theme.ink)
                .tooltip(format!("{name} = {raw_text} = {hex}")),
        );
    }

    let mut caption = vec![
        format!("{} × {bits}-bit", words.len()),
        format!("origin {origin}"),
        format!("{columns} bits a row"),
    ];
    if words.len() <= 4 {
        caption.push(
            words
                .iter()
                .map(|word| format!("0x{word:x}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if before.is_some() {
        caption.push(match changes {
            0 => "unchanged since the stop before".to_owned(),
            n => format!(
                "{n} {} changed since the stop before, outlined",
                if n == 1 { "bit" } else { "bits" }
            ),
        });
    }
    Ok(Drawing {
        width: (width as u32).max(1),
        height: (height.ceil() as u32).max(1),
        caption: Some(caption.join(", ")),
        marks,
    })
}

fn words_of(input: &Value<'_>) -> Result<Words> {
    let values = input.get("values").unwrap_or(&Value::Null);
    let raw = |v: &Value<'_>| match v {
        Value::Wide(v) => Some(*v),
        v => v.whole().map(|v| v as u128),
    };
    let mask = |bits: u32| {
        if bits == 128 {
            u128::MAX
        } else {
            (1 << bits) - 1
        }
    };

    if let Value::Array(Array { kind, .. }) = values {
        if matches!(kind, Kind::F32 | Kind::F64) {
            return Err("bits draws integers, not floats".to_owned());
        }
        let bits = kind.size() as u32 * 8;
        return Ok(Words {
            words: values
                .items()
                .unwrap_or_default()
                .iter()
                .filter_map(raw)
                .map(|v| v & mask(bits))
                .collect(),
            bits,
        });
    }

    let list = values.items().unwrap_or_else(|| vec![values.clone()]);
    let words = list
        .iter()
        .enumerate()
        .map(|(k, v)| {
            let v = v.get("value").unwrap_or(v);
            raw(v).ok_or_else(|| {
                format!(
                    "bits draws integers, and `values{}` is not one",
                    if values.count().is_some() {
                        format!("[{k}]")
                    } else {
                        String::new()
                    }
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let usual = if list
        .iter()
        .any(|v| matches!(v, Value::Int(_) | Value::Wide(_)))
    {
        64
    } else {
        32
    };
    let bits = input
        .whole_in(
            "width",
            1.0..=128.0,
            "`width` must be a whole number of bits from 1 to 128",
        )?
        .map_or(usual, |w| w as u32);
    Ok(Words {
        words: words.into_iter().map(|w| w & mask(bits)).collect(),
        bits,
    })
}
