# CLI reference

Every command and option is built into the binary. Use `microscope help <COMMAND>` for human-readable help or `microscope help --json` for the complete machine-readable schema.

```sh
microscope help record
microscope help --json --depth 1
microscope help --json record
```

## Local commands

### Observe & debug

| Command | Purpose |
| --- | --- |
| `microscope run` | Launch or attach to a program and capture logs, metrics, traces, and CPU profile. |
| `microscope run list` | List local runs stored on this machine. |
| `microscope record` | Record CPU, off-CPU, hardware counter, or syscall profiles to `.usprof`. |
| `microscope bench` | Compare two or more builds with paired unprofiled timings and optional profile diffs. |
| `microscope bench show` | Re-render a saved benchmark JSON report or re-evaluate its threshold. |
| `microscope debug` | Debug a program, running process, or core dump interactively or in batch mode. |
| `microscope debug views` | Check (`check`), explain (`explain`), or replay (`replay`) `.views` type formatters. |
| `microscope web` | Open the local web UI for a run or `.usprof` capture. |
| `microscope dap` | Serve the Debug Adapter Protocol to VS Code or Neovim. |

### Query

| Command | Purpose |
| --- | --- |
| `microscope dashboard` | Open a telemetry dashboard from a local run or JSON file (`dashboard list` lists templates). |
| `microscope logs` | Query or follow logs and events from a local run. |
| `microscope traces` | Find slow or failing spans, or inspect one trace by ID. |
| `microscope metrics` | List metric series or inspect one metric's values and rates. |
| `microscope profile` | Inspect, diff, disassemble, or export a `.usprof` profile (`profile symbolize` adds source lines). |
| `microscope sql` | Run Microscope SQL over a local run (`sql schema` prints tables and columns). |

### Setup

| Command | Purpose |
| --- | --- |
| `microscope visualizer` | Scaffold (`new`), compile (`build`), and preview (`watch`) WebAssembly visualizers. |
| `microscope config` | Manage settings files (`init`, `path`, `show`, `check`) and project trust (`trust`, `untrust`, `trusted`). |
| `microscope help` | Print command help or the full CLI schema as JSON. |

## Global options

- `--color <auto|always|never>`: control terminal color output.
- `-h, --help`: print help for any command or subcommand.
- `-V, --version`: print the `microscope` version.

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success. |
| `1` | The command failed. |
| `2` | The command line was invalid. |
| `3` | A query returned no results. |
| `128+N` | The debugged program died from signal `N`. |
