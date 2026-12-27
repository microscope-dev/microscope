use microscope_visualizer::{
    Color, Context, Drawing, Group, Input, Marks, Path, Rect, Result, Stroke,
};

const SIZE: f64 = 40.0;

fn piece_path(kind: &str) -> &'static str {
    match kind {
        "King" => "M20 4V13 M16 8H24 M13 27C0 10 14 9 20 16C26 9 40 10 27 27Z M20 16V27",
        "Queen" => "M12 27L6 10L15 18L20 6L25 18L34 10L28 27Z",
        "Rook" => "M12 27L14 16L10 13V7H15V11H18V7H22V11H25V7H30V13L26 16L28 27Z M14 16H26",
        "Bishop" => "M13 27Q19 23 14 20Q9 14 20 5L23 8L18 16L25 10Q30 15 26 20Q21 23 27 27Z",
        "Knight" => "M11 27Q22 22 20 16L10 21L7 17L16 8L15 4L22 7Q31 9 29 27Z M16 12H19",
        _ => "M13 27Q18 23 17 19A6 6 0 1 1 23 19Q22 23 27 27Z",
    }
}

fn piece_of(square: &Input<'_>) -> Result<Option<(String, String)>> {
    if square.text("variant").ok() != Some("Some") {
        return Ok(None);
    }
    let val = square
        .get("value")
        .ok_or_else(|| "Some variant has no `value`".to_owned())?;
    let color = val
        .get("color")
        .ok_or_else(|| "piece has no `color`".to_owned())?
        .text("name")?
        .to_owned();
    let kind = val
        .get("kind")
        .ok_or_else(|| "piece has no `kind`".to_owned())?
        .text("name")?
        .to_owned();
    Ok(Some((color, kind)))
}

fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let squares = input.list("squares")?;
    if squares.len() != 64 {
        return Err(format!("expected 64 squares, got {}", squares.len()));
    }
    let turn = input
        .get("turn")
        .and_then(|t| t.text("name").ok())
        .unwrap_or("");
    let prev_squares = ctx.previous.as_ref().and_then(|p| p.list("squares").ok());

    let light = Color::hex(0xf0d9b5);
    let dark = Color::hex(0xb58863);
    let white_piece = Color::hex(0xffffff);
    let black_piece = Color::hex(0x20222b);

    let mut marks = Marks::new();
    for (square, piece) in squares.iter().enumerate() {
        let file = square % 8;
        let rank = square / 8;
        let x = file as f64 * SIZE;
        let y = (7 - rank) as f64 * SIZE;
        let file_ch = (b'a' + file as u8) as char;
        let sq_name = format!("{file_ch}{}", rank + 1);
        let piece_info = piece_of(piece)?;
        let moved = prev_squares
            .as_ref()
            .and_then(|ps| ps.get(square))
            .is_some_and(|old| piece_of(old).ok().flatten() != piece_info);

        let tooltip = match &piece_info {
            Some((color, kind)) => format!("{sq_name}: {color} {kind}"),
            None => sq_name,
        };
        let mut rect = Rect::new(x..x + SIZE, y..y + SIZE)
            .fill(if (file + rank) % 2 == 1 { light } else { dark })
            .tooltip(tooltip)
            .shows(piece);
        if moved {
            rect = rect.stroke(Stroke::new(ctx.theme.changed).width(3.0));
        }
        marks.add(rect);

        if let Some((color, kind)) = piece_info {
            let is_white = color == "White";
            let mut inner = Marks::new();
            inner.add(
                Path::raw(format!("{} M12 27H28L31 33H9Z", piece_path(&kind)))
                    .fill(if is_white { white_piece } else { black_piece })
                    .stroke(
                        Stroke::new(if is_white { black_piece } else { white_piece }).width(1.5),
                    ),
            );
            marks.add(Group::new([x, y], inner));
        }
    }

    let side = (8.0 * SIZE) as u32;
    Ok(Drawing {
        width: side,
        height: side,
        marks,
        caption: Some(format!("{turn} to move")),
    })
}

microscope_visualizer::visualizers! {
    "chess-board" => draw,
}
