use microscope_visualizer::{
    Circle, Color, Context, Drawing, Input, Marks, Polygon, Rect, Result, Stroke,
};

fn draw(input: &Input<'_>, _ctx: &Context<'_>) -> Result<Drawing> {
    let cells = input.list("cells")?;
    let columns = input.number("columns")? as usize;
    if columns == 0 || cells.is_empty() {
        return Err("empty cells".to_owned());
    }
    let rows = cells.len() / columns;
    let alive_fill = Color::hex(0x1a2230);
    let dead_fill = Color::hex(0xf4f6f9);
    let cell_stroke = Stroke::new(Color::hex(0xc0c8d4)).width(0.5);

    let mut marks = Marks::new();
    for (index, cell) in cells.iter().enumerate() {
        let col = index % columns;
        let row = index / columns;
        let alive = cell.raw().number().unwrap_or(0.0) != 0.0;
        let x = (col * 6) as f64;
        let y = (row * 6) as f64;
        marks.add(
            Rect::new(x..x + 6.0, y..y + 6.0)
                .fill(if alive { alive_fill } else { dead_fill })
                .stroke(cell_stroke.clone())
                .tooltip(format!("{col},{row}: {}", if alive { "alive" } else { "dead" }))
                .shows_path(Some(format!("cells[{index}]"))),
        );
    }

    // Marker rotated 30 degrees around (300, 40), matching a 50x20 rect at (0, 0).
    let rad = 30.0_f64.to_radians();
    let (sin, cos) = rad.sin_cos();
    let rot = |dx: f64, dy: f64| [300.0 + dx * cos - dy * sin, 40.0 + dx * sin + dy * cos];
    marks.add(
        Polygon::new(vec![rot(0.0, 0.0), rot(50.0, 0.0), rot(50.0, 20.0), rot(0.0, 20.0)])
            .fill(Color::hex(0xe15759))
            .opacity(0.7)
            .tooltip("marker"),
    );
    marks.add(
        Circle::new([340.0, 240.0], 24.0)
            .stroke(Stroke::new(Color::hex(0x4e79a7)).width(3.0)),
    );

    Ok(Drawing {
        width: (columns * 6) as u32,
        height: (rows * 6) as u32,
        marks,
        caption: None,
    })
}

microscope_visualizer::visualizers! {
    "cells" => draw,
}
