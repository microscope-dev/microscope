# Local dashboards

```sh
microscope run -o ./run -- python3 tests/fixtures/telemetry/python/checkout.py
microscope web --run ./run --dashboard web/src/dashboards/service-health.json
```

`--dashboard` is optional. The server reads the JSON object at launch and never writes it back.
Both links open `/app/dashboards/local` and allow reads of this run. While recording, the server
queries the recorder. After it exits the next request reads the database directly, read-only.
To open one or two captures instead, use `microscope web A.usprof [B.usprof]`.

## Local run HTTP API

Open the printed link first to set the session cookie. Use same-origin `fetch`; POST requires the
matching `Origin` header. Do not send paths, tokens, or a run selector in requests.

- `GET /api/local` reports `target: "run"` for a run, `"captures"` for standalone captures.
- `GET /api/run` returns `{run_id, active, started_at_ns, ended_at_ns, dashboard, capture}`.
  `active` is a boolean. Recorder timestamps are decimal strings or `null`, **not** data bounds.
  `dashboard` is the supplied JSON object or `null`. `capture` is `"/api/captures/0"` for an
  available `profile.usprof` (GET the binary there), otherwise `null`.
- `GET /api/run/schema` returns the CLI schema catalog and best-effort `live_attributes`.

POST JSON to `/api/run/query`, `/api/run/explain` or `/api/run/follow`:

```json
{"sql":"SELECT ts, body FROM logs ORDER BY ts", "service":"checkout", "environment":"staging"}
```

Only `sql` is required. `service`, `environment` and `trace_id` filter `service`, `env` and `trace_id`
before aggregation. Optional `from_ns` and `to_ns` are inclusive decimal Unix nanosecond strings.
Omit both for the whole recorded history through now, as with `microscope sql --run DIR`. Samples
can predate recorder startup. Use explicit bounds for rates over a particular interval.

In the panel editor, **⋯ → Copy CLI command** keeps the time window and filters. For example,
`microscope sql --run DIR --service=checkout --environment=staging -- 'SELECT count(*) FROM spans'`
counts only staging checkout spans. For hosted data, replace `--run DIR` with `--project NAME`.

- Query returns `{columns: [{name, type}], rows: [[...]], truncated: boolean}`. Values are positional.
  `int`, `timestamp` and `duration` are decimal strings (times in nanoseconds); use `BigInt` for
  arithmetic. Floats, booleans, strings, string arrays and nulls retain their JSON types.
- Explain returns the CLI plan with `translated_sql`, `params`, and `window` (null or decimal
  `from_ns` and `to_ns` strings).
- Follow accepts no `to_ns`. It returns NDJSON: `{"type":"meta","columns":[...]}` then
  `{"type":"row","values":[...]}` records using the query cell encoding. Abort the fetch to stop.
  A completed run returns HTTP 409. Request errors use `{"error":"..."}`.
