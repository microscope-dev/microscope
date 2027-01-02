# Web UI & terminal visuals

Microscope can display runs, profiles, and queries in a local browser UI (`microscope web`) or directly inside a Kitty-capable terminal (`--visual`).

## Web UI

Open the latest local run in your browser:

```sh
microscope web
```

Open a specific local run, a `.usprof` capture, or a side-by-side profile diff:

```sh
microscope web --run <RUN_ID>
microscope web app.usprof
microscope web after.usprof --base before.usprof
```

Open a specific dashboard JSON file, bind to another interface, or print the URL without launching a browser:

```sh
microscope web --dashboard service-health
microscope web app.usprof --host 0.0.0.0 --port 8080 --no-open
```

You can also pass `--web` directly to `microscope run`, `microscope record`, `microscope bench`, and `microscope debug` to open the browser UI for that session.

## Terminal visualizations (`--visual`)

`microscope run`, `record`, `profile`, `dashboard`, `logs`, `traces`, `metrics`, and `sql` accept `--visual MODE`:

- `--visual inline` renders a chart or flamegraph directly into your terminal scrollback.
- `--visual interactive` opens a full-screen interactive viewer with zoom, pan, and selection.

Examples:

```sh
microscope profile app.usprof --visual inline
microscope profile app.usprof --visual interactive
microscope record --visual inline -o app.usprof -- ./my-app
microscope dashboard service-health --visual interactive
microscope run --visual interactive --stacks code -- ./my-server
```

On unsupported terminals, pipes, or `TERM=dumb`, `--visual` falls back to plain text output.

### Stack views (`--stacks`)

When viewing CPU flamegraphs in `run` or `profile`, choose how frames are grouped:

- `code`: hide interpreter internals and show application code.
- `tasks`: group by async tasks or goroutines.
- `native`: show raw native frames.

```sh
microscope profile app.usprof --stacks native --visual interactive
```

### Programmatic selection (`--selection-json`)

For scripts and agents, `--selection-json` emits the active visualization selection as typed JSON without needing a TTY:

```sh
microscope profile app.usprof --select hot_loop --selection-json
```
