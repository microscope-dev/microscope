import type { Rows } from "../model";
import { httpCode, outcome } from "./span";

const limit = 10000;
const fields = "ts, duration, trace_id, span_id, service, name, status";
export const requestsSql = `SELECT ${fields}, ${httpCode} FROM spans WHERE kind = 'server' ORDER BY ts DESC LIMIT ${limit + 1}`;

// A panel edited into a different shape still works as a standard trace list.
export function requestSnapshot(result: Rows) {
  if (
    result.columns.map((c) => c.name).join(", ") !== `${fields}, http_code` ||
    result.columns[0]?.type !== "timestamp" ||
    result.columns[1]?.type !== "duration"
  )
    return;
  return result.rows.length > limit
    ? { ...result, truncated: true, rows: result.rows.slice(0, limit) }
    : result;
}

export interface RequestRow {
  ts: bigint;
  duration: number;
  trace: string;
  span: string;
  service: string;
  name: string;
  status: string;
  outcome: "error" | "success" | "other";
}

export interface WindowNs {
  from: bigint;
  to: bigint;
}

export interface Brush extends WindowNs {
  low: number;
  high: number;
}

export interface Filters {
  endpoint: string;
  errors: boolean;
  brush: Brush | null;
}

export function requests(data: Rows) {
  const rows: RequestRow[] = [];
  let from = data.fromNs === undefined ? undefined : BigInt(data.fromNs);
  let to = data.toNs === undefined ? undefined : BigInt(data.toNs);
  for (const [time, ns, trace, span, service, name, status, code] of data.rows) {
    if (time === null || ns === null || !trace || !span) continue;
    const ts = BigInt(String(time));
    if (from === undefined || ts < from) from = ts;
    if (to === undefined || ts > to) to = ts;
    rows.push({
      ts,
      duration: Number(ns),
      trace: String(trace),
      span: String(span),
      service: String(service ?? ""),
      name: String(name || "(unnamed)"),
      status: String(code || status || "unset"),
      outcome: outcome(status, code),
    });
  }
  from ??= 0n;
  return {
    rows,
    window: { from, to: to !== undefined && to > from ? to : from + 1n },
    endpoints: [...new Set(rows.map((r) => r.name))].toSorted(),
  };
}

export function matching(rows: RequestRow[], { endpoint, errors, brush }: Filters) {
  return rows.filter(
    (r) =>
      (!endpoint || r.name === endpoint) &&
      (!errors || r.outcome === "error") &&
      (!brush ||
        (r.ts >= brush.from &&
          r.ts <= brush.to &&
          r.duration >= brush.low &&
          r.duration <= brush.high)),
  );
}

export function fraction(ts: bigint, { from, to }: WindowNs) {
  return Number(ts - from) / Number(to - from);
}

export function instant(f: number, { from, to }: WindowNs) {
  return f === 1 ? to : from + BigInt(Math.round(f * Number(to - from)));
}

export function spike(rows: RequestRow[], { from, to }: WindowNs): Brush {
  const peak = rows.reduce((a, b) => (a.duration >= b.duration ? a : b));
  const width = (to - from + 4n) / 5n;
  const start = peak.ts - width / 2n;
  const left = start < from ? from : start + width > to ? to - width : start;
  return { from: left, to: left + width, low: 0, high: Number.MAX_VALUE };
}

function stats(rows: RequestRow[]) {
  const durations = rows.map((r) => r.duration).toSorted((a, b) => a - b);
  return {
    count: rows.length,
    errors: rows.filter((r) => r.outcome === "error").length,
    p95: durations[Math.ceil(rows.length * 0.95) - 1] ?? 0,
  };
}

export function metrics(rows: RequestRow[], window: WindowNs) {
  const bins = Array.from({ length: 15 }, (): RequestRow[] => []);
  for (const row of rows) bins[Math.min(14, Math.floor(fraction(row.ts, window) * 15))]?.push(row);
  return { ...stats(rows), bins: bins.map((bin) => stats(bin)) };
}

export function clock(ts: bigint, digits = 8) {
  return new Date(Number(ts / 1000000n)).toISOString().slice(11, 11 + digits);
}

export function scale(rows: RequestRow[], log: boolean) {
  const peak = rows.reduce((n, r) => Math.max(n, r.duration), 1);
  const unit = 10 ** Math.floor(Math.log10(peak));
  const top = log ? Math.ceil(Math.log10(1 + peak)) : Math.ceil(peak / unit) * unit;
  const value = (y: number) => (log ? 10 ** ((1 - y) * top) - 1 : (1 - y) * top);
  const position = (d: number) => 1 - (log ? Math.log10(1 + d) : d) / top;
  return { value, position };
}
