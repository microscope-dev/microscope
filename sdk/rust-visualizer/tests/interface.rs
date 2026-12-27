use microscope_visualizer::{
    Anchor, Context, Drawing, Input, Rect, Result, Text,
    value::{Column, ColumnData, Table, Value},
};

fn base_context() -> Value<'static> {
    let hex = |s: &'static str| Value::Str(s);
    Value::Record(vec![
        ("width", Value::Num(640.0)),
        ("height", Value::Num(240.0)),
        ("theme", Value::Str("light")),
        ("zones", Value::List(Vec::new())),
        ("paths", Value::Record(vec![("rows", Value::Str("pool"))])),
        ("path_offsets", Value::Record(vec![("rows", Value::Int(1))])),
        (
            "palette",
            Value::Record(vec![
                ("ink", hex("#1b2230")),
                ("ink2", hex("#3f4756")),
                ("ink3", hex("#565e6d")),
                ("paper", hex("#f6f7f9")),
                ("surface", hex("#ffffff")),
                ("line", hex("#d8dce3")),
                ("accent", hex("#2463c4")),
                ("changed", hex("#a85b00")),
                ("good", hex("#1f7a4d")),
                ("bad", hex("#c0322b")),
                ("series", Value::List(vec![hex("#2463c4"), hex("#d97b1c")])),
                ("heat", Value::List(vec![hex("#f2f5fb"), hex("#2463c4")])),
            ]),
        ),
    ])
}

fn draw_rows(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let limit = ctx.slider("Limit, ms", 0.0..=500.0, 200.0);
    let rows = input.list("rows")?;
    let mut d = Drawing::new(ctx.width, 120);
    for (i, row) in rows.iter().enumerate() {
        let route = row.text("route")?;
        let ms = row.number("ms")?;
        let color = if ms > limit {
            ctx.theme.bad
        } else {
            ctx.theme.good
        };
        let x = i as f64 * 40.0;
        d.add(
            Rect::new(x..(x + 30.0), 10.0..90.0)
                .fill(color)
                .shows(row)
                .tooltip(format!("{route}: {ms} ms")),
        );
    }
    d.caption = Some(format!("{} rows", rows.len()));
    Ok(d)
}

fn draw_frames(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let frames = input.list("frames")?;
    let mut d = Drawing::new(ctx.width, 120);
    for (i, frame) in frames.iter().enumerate() {
        let caller = frame.lookup("parent", &frames)?;
        let name = frame.text("name")?;
        let cost = frame.number("inclusive")?;
        let depth = if caller.is_some() { 1 } else { 0 };
        let y = depth as f64 * 24.0;
        d.add(
            Rect::new((i as f64 * 80.0)..(i as f64 * 80.0 + 75.0), y..(y + 20.0))
                .fill(ctx.theme.series(depth))
                .shows(frame)
                .tooltip(format!("{name}: {cost}")),
        );
        d.add(
            Text::new([i as f64 * 80.0 + 4.0, y + 10.0], name)
                .anchor(Anchor::Left)
                .fill(ctx.theme.ink),
        );
    }
    d.caption = Some(format!("{} frames", frames.len()));
    Ok(d)
}

#[test]
fn same_visualizer_draws_debugger_list_and_dashboard_columnar_table() {
    // 1. Debugger-style List of Records (with path_offsets = 1 so rows[0] -> pool[1])
    let list_msg = Value::Record(vec![
        ("context", base_context()),
        (
            "input",
            Value::Record(vec![(
                "rows",
                Value::List(vec![
                    Value::Record(vec![("route", Value::Str("/a")), ("ms", Value::Num(120.0))]),
                    Value::Record(vec![("route", Value::Str("/b")), ("ms", Value::Num(320.0))]),
                ]),
            )]),
        ),
    ]);
    let list_out = microscope_visualizer::run_on(&list_msg, draw_rows).expect("list draw");
    // Verify pool[1] and pool[2] appear in the wire output (due to path_offset = 1)!
    assert!(list_out.windows(7).any(|w| w == b"pool[1]"));
    assert!(list_out.windows(7).any(|w| w == b"pool[2]"));

    // 2. Dashboard-style Columnar Table (exact same visualizer function!)
    let ms_bytes: Vec<u8> = [120.0_f64, 320.0_f64]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let route_offsets: Vec<u8> = [0_u32, 2, 4].iter().flat_map(|v| v.to_le_bytes()).collect();
    let table = Table {
        row_count: 2,
        columns: vec![
            Column {
                name: "route",
                data: ColumnData::Str {
                    valid: None,
                    offsets: &route_offsets,
                    data: b"/a/b",
                },
            },
            Column {
                name: "ms",
                data: ColumnData::F64 {
                    valid: None,
                    bytes: &ms_bytes,
                },
            },
        ],
    };
    let table_msg = Value::Record(vec![
        ("context", base_context()),
        ("input", Value::Record(vec![("rows", Value::Table(table))])),
    ]);
    let table_out = microscope_visualizer::run_on(&table_msg, draw_rows).expect("table draw");
    assert_eq!(
        list_out, table_out,
        "identical rows from list vs columnar table must emit identical bytes"
    );
}

#[test]
fn frames_visualizer_walks_parent_links() {
    let msg = Value::Record(vec![
        ("context", base_context()),
        (
            "input",
            Value::Record(vec![(
                "frames",
                Value::List(vec![
                    Value::Record(vec![
                        ("name", Value::Str("main")),
                        ("parent", Value::Int(-1)),
                        ("inclusive", Value::Num(100.0)),
                    ]),
                    Value::Record(vec![
                        ("name", Value::Str("work")),
                        ("parent", Value::Int(0)),
                        ("inclusive", Value::Num(60.0)),
                    ]),
                ]),
            )]),
        ),
    ]);
    let out = microscope_visualizer::run_on(&msg, draw_frames).expect("frames draw");
    assert!(out.windows(9).any(|w| w == b"frames[0]"));
    assert!(out.windows(9).any(|w| w == b"frames[1]"));
}

#[test]
fn enum_variant_and_map_input_methods() {
    let draw = |input: &Input<'_>, ctx: &Context<'_>| -> Result<Drawing> {
        let (ename, eval) = input.enum_of("state")?;
        assert_eq!(ename, Some("Ready"));
        assert_eq!(eval.as_integer()?, 2);

        let (vname, payload) = input.variant("result")?;
        assert_eq!(vname, "Ok");
        assert_eq!(payload.unwrap().as_text()?, "done");

        let pairs = input.entries("counts")?;
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0.as_text()?, "http");
        assert_eq!(pairs[0].1.as_whole()?, 42);
        assert_eq!(pairs[1].0.as_text()?, "sql");
        assert_eq!(pairs[1].1.as_whole()?, 7);

        let mut d = Drawing::new(ctx.width, 60);
        d.add(Rect::new(0.0..10.0, 0.0..10.0).fill(ctx.theme.good));
        Ok(d)
    };

    let msg = Value::Record(vec![
        ("context", base_context()),
        (
            "input",
            Value::Record(vec![
                (
                    "state",
                    Value::Enum {
                        name: Some("Ready"),
                        value: Box::new(Value::Int(2)),
                    },
                ),
                (
                    "result",
                    Value::Enum {
                        name: Some("Ok"),
                        value: Box::new(Value::Str("done")),
                    },
                ),
                (
                    "counts",
                    Value::Map(vec![
                        (Value::Str("http"), Value::Int(42)),
                        (Value::Str("sql"), Value::Int(7)),
                    ]),
                ),
            ]),
        ),
    ]);
    let out = microscope_visualizer::run_on(&msg, draw).expect("enum/map draw");
    assert_eq!(out[0], 0);
}
