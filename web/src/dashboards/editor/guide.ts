import type { Projection } from "../packages/project";

/** What each chart draws, its icon path on a 16 unit grid, a query that fits it, and option names. */
export const guides: Record<
  Projection,
  { about: string; icon: string; sql?: string; options?: Record<string, string> }
> = {
  table: {
    icon: "M2 3h12v10H2zM2 6.5h12M2 9.75h12M6 3v10",
    about: "Shows rows in query order. Hover or focus a row to read every column.",
    sql: "SELECT name, count(*) AS requests, quantile(0.99, duration) AS p99 FROM spans GROUP BY name ORDER BY p99 DESC LIMIT 20",
  },
  stat: {
    icon: "M3 11a5 5 0 0 1 10 0M8 11l2.5-3.5",
    about: "Shows one number. Aggregate to a single row.",
    sql: "SELECT count(*) AS requests FROM spans WHERE kind = 'server'",
  },
  line: {
    icon: "M2 12l3-4 3 2 3-6 3 3",
    about: "Draws one value over time. Return one row per time bucket.",
    sql: "SELECT time_bucket(ts, '1 minute') AS t, count(*) AS value FROM logs GROUP BY t ORDER BY t",
  },
  bars: {
    icon: "M3 13V8M6 13V4M9 13V7M12 13V5",
    about: "Draws one bar per time bucket.",
    sql: "SELECT time_bucket(ts, '1 minute') AS t, count(*) AS value FROM spans WHERE kind = 'server' GROUP BY t ORDER BY t",
  },
  latency: {
    icon: "M2 12l3-5 3 3 3-6 3 4M2 5h12",
    about: "Draws latency over time against a budget. Name the value column ms.",
    sql: "SELECT time_bucket(ts, '1 minute') AS t, quantile(0.95, duration) / 1000000 AS ms FROM spans WHERE kind = 'server' GROUP BY t ORDER BY t",
    options: { above: "Budget (ms)" },
  },
  ranked: {
    icon: "M3 4h10M3 8h7M3 12h4",
    about: "Ranks labels by value, largest first.",
    sql: "SELECT name AS label, quantile(0.95, duration) / 1000000 AS p95_ms FROM spans WHERE kind = 'server' GROUP BY label ORDER BY p95_ms DESC",
  },
  breakdown: {
    icon: "M2 6h12v4H2zM7 6v4M11 6v4",
    about: "Shows each label’s share of the returned total. Use Ranked for negative values.",
    sql: "SELECT name AS label, count(*) AS value FROM spans WHERE kind = 'server' GROUP BY label ORDER BY value DESC",
  },
  histogram: {
    icon: "M2 13V9h3V5h3v3h3v5H2",
    about: "Counts rows per numeric bucket.",
    sql: "SELECT floor(duration / 10000000) * 10 AS bucket_ms, count(*) AS count FROM spans WHERE kind = 'server' GROUP BY floor(duration / 10000000) * 10 ORDER BY bucket_ms",
  },
  heatmap: {
    icon: "M2 2h5v5H2zM9 2h5v5H9zM2 9h5v5H2zM9 9h5v5H9z",
    about: "Counts rows per time bucket and numeric bucket.",
    sql: "SELECT time_bucket(ts, '1 minute') AS t, floor(duration / 10000000) * 10 AS bucket_ms, count(*) AS count FROM spans WHERE kind = 'server' GROUP BY t, floor(duration / 10000000) * 10 ORDER BY t",
  },
  logs: {
    icon: "M2 4h12M2 7h12M2 10h12M2 13h8",
    about: "Lists log lines, newest first.",
    sql: "SELECT ts, severity, body, service, trace_id FROM logs ORDER BY ts DESC LIMIT 200",
  },
  traces: {
    icon: "M2 4h6M4 8h8M3 12h11",
    about: "Lists requests by duration and links each to its trace.",
    sql: "SELECT ts, duration, trace_id, service, name FROM spans WHERE kind = 'server' ORDER BY duration DESC LIMIT 100",
  },
  timeline: {
    icon: "M2 4h5M6 8h7M3 12h6",
    about: "Places each row on a time axis by start and duration.",
    sql: "SELECT ts, duration, name AS label, service, status FROM spans ORDER BY ts DESC LIMIT 200",
  },
  waterfall: {
    icon: "M2 3h10M4 6h7M6 9h4M8 12h5",
    about: "Nests spans under their parents.",
    sql: "SELECT ts, duration, name, service, status, trace_id, span_id, parent_id FROM spans ORDER BY ts DESC LIMIT 500",
  },
  flame: { icon: "M2 13h12M3 10h9M4 7h5M5 4h2", about: "Stacks sampled CPU by call path." },
  differential: {
    icon: "M2 13h12M3 10h9M4 7h5M5 4h2M11 3l3 3-3 3",
    about: "Colors a flame graph by change against a baseline.",
  },
  tree: {
    icon: "M3 3v10M3 6h4M3 10h4M9 6h5M9 10h4",
    about: "Lists call paths as an expandable tree.",
  },
  functions: { icon: "M2 4h12M2 8h9M2 12h6", about: "Ranks functions by self and total CPU." },
  comparison: {
    icon: "M2 4h5M9 4h5M2 8h4M9 8h3M2 12h3M9 12h5",
    about: "Compares functions against a baseline.",
  },
};

/** What a column needs to hold to fill each role. */
export const needs: Record<string, string> = {
  time: "a timestamp, like ts or time_bucket(ts, '1 minute') AS t",
  value: "a number, like count(*) AS value",
  label: "text naming each row, like name AS label",
  bucket: "a number for the bucket, like floor(duration / 10000000) * 10 AS bucket",
  count: "a number per bucket, like count(*) AS count",
  severity: "the log level column, severity",
  message: "the log text, like body",
  duration: "a duration, like duration",
  trace: "a trace ID, like trace_id",
  span: "a span ID, like span_id",
  parent: "the parent span ID, like parent_id",
  service: "the service name",
  status: "the span status",
};
