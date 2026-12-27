use microscope_visualizer::{Context, Drawing, Image, Input, Marks, Pixels, Rect, Result};

fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let cells = input.list("cells")?;
    let columns = input.number("columns")? as usize;
    let generation = input.number("generation")? as u64;
    if columns == 0 || cells.is_empty() {
        return Err("empty grid".to_owned());
    }
    let rows = cells.len() / columns;
    let prev_cells = ctx.previous.as_ref().and_then(|p| p.list("cells").ok());
    let mut rgba = Vec::with_capacity(cells.len() * 4);
    for (i, cell) in cells.iter().enumerate() {
        let alive = cell.raw().number() == Some(1.0);
        let was_dead = prev_cells
            .as_ref()
            .and_then(|p| p.get(i))
            .is_some_and(|v| v.raw().number() == Some(0.0));
        let [r, g, b] = if !alive {
            [238, 241, 245]
        } else if was_dead {
            [176, 80, 10]
        } else {
            [26, 34, 48]
        };
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    let width = (columns * 6) as f64;
    let height = (rows * 6) as f64;
    let pixels = Pixels::rgba(columns, rgba);
    let mut marks = Marks::new();
    marks.add(Image::new(Rect::new(0.0..width, 0.0..height), &pixels).tooltip("cells"));
    Ok(Drawing {
        width: width as u32,
        height: height as u32,
        marks,
        caption: Some(format!("generation {generation}")),
    })
}

microscope_visualizer::visualizers! {
    "life" => draw,
}
