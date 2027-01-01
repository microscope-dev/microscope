# Terminal visualizations

Microscope can render profile flamegraphs, differential flamegraphs, telemetry charts,
and debugger visualizers directly inside terminals that implement the Kitty graphics
protocol. Terminal graphics are **strictly opt-in** so default CLI output, scripts, pipes,
and `microscope dap` never emit graphics or probe escape sequences.

## Commands

### Profiles and recordings

```sh
# Inline scrollback flamegraph (exits after printing)
microscope profile --visual=inline capture.usprof
microscope profile --visual=inline --base before.usprof after.usprof

# Interactive alt-screen viewer (mouse hover/click, arrows, search, zoom)
microscope profile --visual=interactive capture.usprof
microscope record --visual=interactive -o capture.usprof -- ./my-app

# Typed JSON selection without a TTY (leaves --json schemas untouched)
microscope profile --selection-json --focus parse_json capture.usprof
```

Interactive profile controls:

- **Move selection:** Arrow keys or mouse hover (`SGR-Pixel` `?1016` when supported, else `SGR` cell coordinates).
- **Zoom / unzoom:** `Enter` or left-click to focus a frame, `Esc` to pop focus, `Home` to return to root.
- **Scroll:** Mouse wheel, `PageUp`, `PageDown`.
- **Search:** `/` to filter incrementally, `Enter` to focus match, `n` for next match, `Esc` to cancel.
- **Job control & exit:** `Ctrl-Z` suspends cleanly (leaving alt-screen and restoring cooked `termios`), `fg` re-probes and redraws, `q` or `Ctrl-C` exits.

### Telemetry and cross-signal drill-down

```sh
microscope metrics http_duration --visual=interactive
microscope logs -f --visual=interactive
microscope traces --visual=interactive
microscope metrics --service-health --visual=inline
microscope metrics http_duration --selection-json --select "(250, 500] ms"
```

In interactive telemetry mode, selecting a histogram bucket drills into spans in the
exact half-open nanosecond interval `[from_ns, to_ns)`, and from a span into its
trace-linked logs and in-range same-service CPU samples. `Space` / `p` pauses display
updates while background tailing continues and reconciles skipped counts on resume; `Esc`
navigates back.

### Debugger REPL

Inside an interactive `microscope debug` session, `draw` runs any of the 10 built-in
visualizers (`line-plot`, `bar-chart`, `scatter-plot`, `histogram`, `box-plot`,
`donut-chart`, `heatmap`, `flame-graph`, `bitmap`, `bits`) or custom
`.microscope/views/*.wasm` modules while `rustyline` is parked between prompts:

```text
(microscope) draw m
(microscope) draw -r heatmap m
(microscope) draw -i -r cells life
(microscope) draw --set scale=2.0 life
```

`draw` fits the drawing to the available space using the terminal’s cell dimensions.
Partial cells get background padding so drawings keep their proportions. Use `draw -i`
for a larger view with hover and click support.

Stepping, continuing, switching frames/threads, mutating variables (`set`/`call`), or
reloading views invalidates cached drawings and selection paths before any target memory
read. `microscope dap` never emits terminal graphics or probe bytes.

## Probing your terminal

Run the built-in 2-second diagnostic tool to verify capability negotiation, probe RTT,
inline sRGB/Display-P3 swatch rendering, 4-corner mouse calibration, and local
`2160 × 950` raster/compression latency:

```sh
microscope-tools term-probe --swatch --corners
microscope-tools term-probe --bench --bench-runs 50 --json
```

## Empirically verified terminal matrix

Only routes directly tested with `microscope-tools term-probe`, live interactive sessions,
or the automated `libghostty-vt` POSIX PTY harness are listed as verified below. Other
terminals remain unverified until measured directly.

| Route | Platform | `--visual=inline` | `--visual=interactive` | Notes |
| --- | --- | --- | --- | --- |
| **Rex** | macOS `arm64` | Verified (`f=100` PNG) | Verified (`?1016` pixel mouse, Kitty keyboard) | Live probe RTT `0.19 ms`, swatch ACK `0.27 ms` (`1.0x`) |
| **Ghostty 1.4.0** | macOS `arm64` | Verified (`f=100` PNG, `2.0x` Retina, light theme) | Verified (`?1016` pixel mouse, Kitty keyboard) | Live probe RTT `1.64 ms`, `720×192` swatch ACK `0.51 ms`; REPL `draw -r heatmap` verified |
| **Herdr 0.9.5** (inside Ghostty 1.4.0) | macOS `arm64` | Verified (`f=100` PNG, `2.0x` Retina) | Verified (`?1016` pixel mouse, Kitty keyboard, zoom/unzoom/quit) | Live probe RTT `0.29 ms`, `720×192` swatch ACK `0.56 ms`; REPL `draw -r heatmap` verified |
| **Ghostty 1.4.0 over OpenSSH** | macOS `arm64` -> Linux `x86_64` | Verified (`f=100` PNG, `2.0x` Retina) | Verified (`?1016` pixel mouse, Kitty keyboard) | Live SSH probe RTT `57.1 ms`, `720×192` swatch ACK `70.7 ms` |
| **Headless `libghostty-vt` PTY** | macOS `arm64`, Linux `x86_64` | Verified (`f=100` PNG) | Verified (`?1016`, Kitty keyboard, `SIGTSTP`/`SIGCONT`, `2x -> 1x` resize) | Automated CI UAT in `just verify` |
| **`tmux` inside Ghostty (`allow-passthrough` off / on)** | macOS `arm64`, Linux `x86_64` | Safe text fallback | Safe text fallback | Clean fallback at `~151 ms` with zero leaked escape bytes (`tmux` strips unwrapped Kitty APCs) |
| **Plain PTY / `TERM=dumb` / pipes / backgrounded pgrp** | macOS `arm64`, Linux `x86_64` | Safe text fallback | Safe text fallback | Emits zero probe/APC bytes when piped, `TERM=dumb`, or non-foreground (zero `SIGTTOU`) |

### Measured `2160 × 950` (`2x`) CPU pipeline latency

Measured with `microscope-tools term-probe --bench --bench-runs 50` (release build;
covers the local CPU pipeline `project -> guest -> resolve -> raster -> compress -> encode`
excluding one-time WASM compilation, PTY write/ACK RTT, and physical display scanout
timing, which is unmeasured where screen capture is unavailable):

| Fixture | Platform | Cold open | Warm highlight (`p50` / `p95`) | Warm zoom (`p50` / `p95`) | Avg wire size | Peak RSS |
| --- | --- | --- | --- | --- | --- | --- |
| `terrain` (31 frames) | macOS `arm64` | `10.11 ms` | `0.000 ms` / `0.000 ms` | `4.20 ms` / `6.77 ms` | `144 KiB` | `27.4 MiB` |
| `dense` (8,191 frames) | macOS `arm64` | `53.00 ms` | `0.000 ms` / `0.001 ms` | `14.77 ms` / `39.79 ms` | `219 KiB` | `59.6 MiB` |
| `terrain` (31 frames) | Linux `x86_64` | `12.98 ms` | `0.000 ms` / `0.001 ms` | `4.57 ms` / `8.30 ms` | `144 KiB` | `47.5 MiB` |
| `dense` (8,191 frames) | Linux `x86_64` | `41.34 ms` | `0.000 ms` / `0.001 ms` | `17.47 ms` / `31.41 ms` | `219 KiB` | `61.1 MiB` |

Both warm highlight (`< 50 ms` budget) and warm zoom (`< 100 ms` budget) remain well
within target latency while holding at most one in-flight and one coalesced pending frame.
