# Views & visualizers

Microscope lets you customize how your own data types appear in the debugger, web UI, and terminal using `.views` files and WebAssembly visualizers.

## Custom type views (`.views`)

A `.views` file tells Microscope how to format a type's summary and children without running code inside the target process. Place `.views` files in `.microscope/views/` (loaded automatically) or pass `--views FILE` / `--views-dir DIR` to `microscope debug`.

Example (`intvec.views`):

```text
microscope-views 1

view c intvec {
    check n <= cap
    show sequence(n) for i in range(n) => data[i]
    field capacity = cap
}
```

Views support sequences, maps, text buffers, tagged unions (`match`), linked lists (`list`), binary trees (`inorder`), and extensions (`extend`) across C, C++, Rust, Go, Zig, and Python types.

Check which views bind to a binary's types, or explain why a view did or did not match a specific type:

```sh
microscope debug views check ./target/debug/my-app
microscope debug views explain ./target/debug/my-app "app::Point"
```

Replay recorded view kernel runs in CI without launching the target program:

```sh
microscope debug views replay ./views-recording.json
```

## WebAssembly visualizers

When text summaries are not enough (for example, 2D grids, trees, waveforms, or 3D meshes), write a standalone WebAssembly visualizer. Visualizers run inside a sandboxed `wasmi` runtime with zero host imports.

Scaffold a new Rust visualizer (created in `.microscope/views` by default):

```sh
microscope visualizer new my-grid
```

Build the `.wasm` module and verify it has zero imports:

```sh
microscope visualizer build .microscope/views/my-grid
```

Rebuild on save with a live-reloading browser preview:

```sh
microscope visualizer watch .microscope/views/my-grid
```

In CI, pass `--check` to `build` to verify a checked-in `.wasm` matches the source byte-for-byte, or `--once` to `watch` to run a single `wasmi` validation draw and exit:

```sh
microscope visualizer build --check .microscope/views/my-grid
microscope visualizer watch --once .microscope/views/my-grid
```
