# Write a visualizer

Microscope visualizers are zero-import WebAssembly modules (`microscope_visual_v1`).
The same `.wasm` module works in the debugger (via `.views` rules) and in dashboards
(from SQL queries or CPU profiles), and runs inside a strict sandbox with no network,
filesystem, or host-function imports.

Start Microscope from your project root. It watches `.microscope/views` by default;
`--views-dir DIR` selects another directory. Commit each `.wasm` module beside its
source file so teammates and CI can verify reproducible builds.

## Quick start

Scaffold, build, and live-reload a visualizer:

```sh
microscope visualizer new pool
microscope visualizer build .microscope/views/pool
microscope visualizer watch .microscope/views/pool
```

Use `--lang rust` (default), `--lang c`, or `--lang zig`.

- `microscope visualizer new <name>` creates a starter project (`Cargo.toml` + `src/lib.rs`,
  `<name>.c`, or `<name>.zig`) with an interactive slider and selectable marks.
- `microscope visualizer build [path]` compiles to `wasm32-unknown-unknown` (Rust) or
  `wasm32-freestanding` (C/Zig), verifies zero imports and a valid `microscope.visualizers`
  custom section, and writes `<name>.wasm`. Pass `--check` in CI to verify the rebuilt
  binary matches the committed `.wasm` byte-for-byte.
- `microscope visualizer watch [path]` rebuilds on save, runs a `wasmi` validation draw
  printing the size, mark count, controls, and caption to your terminal, and serves a
  live-reloading preview endpoint. Pass `--once` to build, check, and exit.

## The marks SDK (Rust)

A visualizer is one pure function from `(&Input, &Context)` to `Result<Drawing>`,
exported with `microscope_visualizer::visualizers!`:

```rust
use microscope_visualizer::{Anchor, Context, Drawing, Input, Marks, Rect, Result, Text};

fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let limit = ctx.slider("Limit (ms)", 50.0..=500.0, 200.0);
    let rows = input.list("rows")?;
    let mut marks = Marks::new();
    let width = f64::from(ctx.width);
    let step = width / rows.len().max(1) as f64;

    for (i, row) in rows.iter().enumerate() {
        let ms = row.number("ms")?;
        let x = i as f64 * step;
        marks.add(
            Rect::new(x..(x + step - 2.0).max(1.0), 20.0..120.0)
                .fill(if ms > limit { ctx.theme.bad } else { ctx.theme.good })
                .tooltip(format!("{ms:.1} ms"))
                .shows(row),
        );
    }

    marks.add(
        Text::new([8.0, 14.0], format!("Limit: {limit:.0} ms"))
            .anchor(Anchor::Left)
            .fill(ctx.theme.ink),
    );

    Ok(Drawing {
        width: ctx.width,
        height: 140,
        marks,
        caption: Some(format!("{} rows, limit {limit:.0} ms", rows.len())),
    })
}

microscope_visualizer::visualizers! {
    "team/latency-limit" => draw,
}
```

One `.wasm` module can export multiple visualizers in `visualizers! { "pool" => pool, "routes" => routes }`.

### Marks, tooltips, and shared selection

Every shape (`Rect`, `Circle`, `Dot`, `Line`, `Polygon`, `Path`, `Text`, `Group`, `Image`)
becomes a mark when added to `Marks`:

- `.shows(&value)` links a mark to the input element it represents. The host derives
  click selection, keyboard navigation, cross-card hover highlighting (every card showing
  the same value lights up together), and default tooltips automatically when `.tooltip(...)`
  is omitted.
- `.shows_time(from_ns..to_ns)` on a `Rect` declares the linear nanosecond time axis for
  dashboard crosshair synchronization and drag-to-zoom. On debugger cards it is ignored, so
  the same visualizer function can serve both debugger and dashboard panels.

### Interactive controls

Ask the host for controls on `Context`:

- `ctx.slider("Threshold", 0.0..=100.0, 50.0) -> f64`
- `ctx.toggle("Log scale", false) -> bool`
- `ctx.choice("Order", ["By value", "By name"]) -> &'static str`

The host renders each control once across sibling cards, persists its value across redraws,
and keeps controls visible even when a draw returns `Err(...)` so the user can adjust a
control back into a valid range.

### Comparing stops and formatting time

- `ctx.previous` holds the input from the previous debugger stop, if any.
- `ctx.theme` provides semantic colors (`ink`, `ink2`, `ink3`, `paper`, `surface`, `line`,
  `accent`, `changed`, `good`, `bad`, `series(i)`, `heat(t)`).
- `ctx.zones()` converts nanosecond epoch timestamps to the user's chosen local clock or UTC
  without shipping tzdata inside your module.

## Dashboards

Drop any compiled `.wasm` visualizer into `.microscope/views/` (or load a folder / `.wasm`
files on the **Visualizers** page in the web UI). Microscope discovers every name listed in
the module's `microscope.visualizers` custom section automatically.

- **SQL panels** pass `rows` as a columnar table whose fields match the SQL query's column
  names (timestamps arrive as exact nanosecond integers), plus `range` (`fromNs`, `toNs`,
  `resolution`, `truncated`).
- **CPU profile panels** pass `frames` as a columnar table (`key`, `name`, `parent`, `depth`,
  `self`, `inclusive`, optional `baseline`) and `unit`.

## Debugger

Place `<name>.wasm` and `<name>.views` together in `.microscope/views/` (or `--views-dir`).
A `.views` rule maps fields of a program type onto named visualizer inputs, and supports
array slices (`pool[0..count]`, `pool[:count]`, `pool[1..3]`, `pool[n:]`):

```
microscope-views 1

extend c++ Tree {
    visualize "tree" {
        nodes = pool[0..count]
        root = root
    }
}
```

When a slice starts past index `0` (such as `pool[1..3]`), the host sends the starting
offset so clicking item `0` in the drawing selects `pool[1]`.

See `tests/fixtures/c/life/life.rs`, `tests/fixtures/cpp/tree/tree.rs`, and
`tests/fixtures/rust/chess/chess-board.rs` for complete debugger visualizers, and
`views/visualizers-wasm/src/` for all 15 built-ins.

## C and Zig SDKs

Header-only / single-file freestanding SDKs live at:

- `sdk/c/microscope_visualizer.h`
- `sdk/zig/microscope_visualizer.zig`

Both produce zero-import `wasm32-freestanding` modules with the `microscope.visualizers`
custom section and work identically under the browser sandbox and `wasmi`.

## Isolation

Every draw runs in a fresh WebAssembly instance with zero host imports inside a dedicated
worker in an opaque-origin iframe (`sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'wasm-unsafe-eval'; worker-src blob:`).
Modules cannot access the page, DOM, cookies, storage, network, or timers. Long-running
draws are terminated after 2 seconds (browser) or fuel exhaustion (`wasmi`), and the host
strictly validates every decoded display list before rendering.
