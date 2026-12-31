# Getting started

Microscope is one binary for debugging, profiling, and local observability on Linux `x86_64` and macOS `arm64`.

## Observe a program locally

Run a program under `microscope run` to collect its stdout/stderr logs, OpenTelemetry traces and metrics, StatsD/DogStatsD metrics, Prometheus `/metrics` endpoints, and a CPU profile into a local run directory:

```sh
microscope run -- ./server --port 8080
```

Microscope sets `OTEL_EXPORTER_OTLP_ENDPOINT`, `STATSD_HOST`/`STATSD_PORT`, `DD_DOGSTATSD_SOCKET`, and `PYTHONUNBUFFERED=1` in the child environment unless you already set them, and auto-discovers listening Prometheus `/metrics` ports.

Query the run while it is running or after it exits:

```sh
microscope logs --level error
microscope traces --errors
microscope metrics
microscope profile
microscope sql "SELECT service, count(*) AS n FROM spans GROUP BY service"
```

Open the browser dashboard alongside the process with `--web`, or inspect a finished run later:

```sh
microscope run --web -- ./server --port 8080
microscope web
```

See [Local dashboards](/reference/local-dashboards) for the local run HTTP API and custom dashboard JSON files.

## Profile a program

Record CPU samples, off-CPU waits, and system calls from outside the process:

```sh
microscope record -o out.usprof --report -- ./program arg1
microscope record --attach 1234 --duration 30s
```

Inspect or compare recordings from the terminal or the web UI:

```sh
microscope profile out.usprof --tree
microscope profile --base before.usprof after.usprof
microscope web out.usprof
```

See [Profiling](/profiling) for presets, kernel stacks, continuous segments, and deferred symbolization.

## Debug a program

Launch a program, attach to a running process, or open a core dump:

```sh
microscope debug ./server -- --port 8080
microscope debug --attach 1234
microscope debug --core core.1234
microscope debug --web ./server -- --port 8080
```

For scripts and CI, run commands non-interactively with `--batch`:

```sh
microscope debug --batch -e 'break main' -e run -e backtrace ./server
```

See [Debugging](/debugging) and [Editors](/editors) for REPL commands, VS Code, and Neovim.

## Configure defaults

Create a commented user settings file and inspect effective settings:

```sh
microscope config init
microscope config show
```

See [Configuration](/reference/configuration), [Command line](/reference/command-line), [Offline Linux](/offline-linux), and [macOS](/macos).
