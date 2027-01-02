# Run & telemetry

`microscope run` launches a program (or attaches to one) and captures its logs, metrics, traces, and CPU profile into a local run directory.

## Capture a local run

Run a program and collect everything:

```sh
microscope run -- ./my-server --port 8080
```

Choose specific signals, scrape a Prometheus endpoint, or attach to an existing process:

```sh
microscope run --collect logs,traces,profile -- ./my-server
microscope run --scrape http://127.0.0.1:8080/metrics -- ./my-server
microscope run --attach 12345
```

Open the browser UI or a live terminal dashboard while the program runs:

```sh
microscope run --web -- ./my-server
microscope run --visual interactive -- ./my-server
```

List stored local runs on this machine:

```sh
microscope run list
```

By default, runs are saved under `$XDG_STATE_HOME/microscope/runs/<ID>`. Pass `--output DIR` to write to a specific directory, or `--retain 2GB` to cap disk usage.

## Query logs, traces, and metrics

All query commands read the latest local run by default. Pass `--run ID|DIR` to query an older run.

### Logs

```sh
microscope logs
microscope logs --level error --limit 50
microscope logs --service api --grep "timeout"
microscope logs --follow
```

### Traces

```sh
microscope traces --slow --limit 20
microscope traces --errors
microscope traces <TRACE_ID>
```

### Metrics

```sh
microscope metrics
microscope metrics http_requests_total --by status --bucket 1m
microscope metrics --service-health
```

## Dashboards

List available built-in and project-local dashboards, then open one:

```sh
microscope dashboard list
microscope dashboard service-health
microscope dashboard capture --visual interactive
```

## SQL queries

Run Microscope SQL directly over a local run:

```sh
microscope sql "SELECT service, severity, count(*) FROM logs GROUP BY service, severity"
microscope sql "SELECT name, duration_ns FROM spans ORDER BY duration_ns DESC LIMIT 10"
```

Inspect all tables, columns, and functions in the schema:

```sh
microscope sql schema
microscope sql schema spans
```

The main tables are `logs`, `spans`, `metrics`, `histograms`, `series`, and `attributes`.

## Output formats

Query commands print a table on a terminal and NDJSON in a pipe. Override with `--format` (`table`, `ndjson`, `json`), `--json`, or `--explain` to inspect the generated query plan without executing it:

```sh
microscope logs --level error --json
microscope traces --slow --explain
```
