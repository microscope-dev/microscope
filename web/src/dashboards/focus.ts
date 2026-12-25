import { decode, encode, text } from "../url";
import type { Rows } from "./model";
import type { Scope } from "./sql";

export interface Focus {
  fn?: string;
  trace?: string;
  bucket?: { fromNs: string; toNs: string };
  span?: { fromNs: string; toNs: string; service: string };
}

const selection = { fn: text(), trace: text(), span: text() };
const validTrace = (value: string) => /^[a-f\d]{32}$/iu.test(value) && !/^0+$/u.test(value);

export function linkedTrace(search: string) {
  const { trace } = decode(selection, search);
  return validTrace(trace) ? trace.toLowerCase() : undefined;
}

export function linkedFocus(id: string, search: string): Focus {
  const { fn } = decode(selection, search);
  if (id === "live" && fn.trim()) return { fn };
  return {};
}

export const withoutFocus = (search: string) =>
  encode(selection, { fn: "", trace: "", span: "" }, search);

/** Returns a path + search + hash with `trace` set to a valid 32-hex ID, or cleared when empty. */
export function urlWithTrace(
  pathname: string,
  search: string,
  hash: string,
  trace?: string,
): string {
  const next = trace && validTrace(trace) ? trace.toLowerCase() : "";
  return `${pathname}${encode({ trace: text() }, { trace: next }, search)}${hash}`;
}

export function waterfallTraces(data: Rows, fields: Record<string, string> = {}) {
  const column = data.columns.findIndex(({ name }) =>
    fields.trace ? name === fields.trace : name === "trace_id" || name === "trace",
  );
  if (column < 0) return;
  const groups = new Map<string, Rows["rows"]>();
  for (const row of data.rows) {
    const key = String(row[column] ?? "");
    const group = groups.get(key);
    if (group) group.push(row);
    else groups.set(key, [row]);
  }
  return groups.size > 1 ? groups : undefined;
}

function intersect(scope: Scope, fromNs: string, toNs: string) {
  return {
    fromNs: scope.fromNs && BigInt(scope.fromNs) > BigInt(fromNs) ? scope.fromNs : fromNs,
    toNs: scope.toNs && BigInt(scope.toNs) < BigInt(toNs) ? scope.toNs : toNs,
  };
}

export function profileScope(scope: Scope, { span, bucket, fn }: Focus) {
  if (span?.service && scope.service && span.service !== scope.service)
    throw new Error("The selected span is outside the current service.");
  const range = { ...scope, ...(fn ? { fn } : {}) };
  for (const window of [bucket, span]) {
    if (window) Object.assign(range, intersect(range, window.fromNs, window.toNs));
  }
  if (span?.service) range.service = span.service;
  return range;
}

export function sqlFocus(sql: string, focus: Focus, scope: Scope) {
  const filters: Partial<Scope> = {};
  if (focus.trace && /\bfrom\s+(?:logs|spans)\b/iu.test(sql)) filters.trace = focus.trace;
  if (focus.bucket && !/time_bucket\s*\(/iu.test(sql)) {
    const { fromNs, toNs } = focus.bucket;
    // SQL windows include both ends. Never expand a partial edge bucket.
    return { ...filters, ...intersect(scope, fromNs, String(BigInt(toNs) - 1n)) };
  }
  return filters;
}

export function pick(focus: Focus, data: Rows, index: number, sql: string): Focus {
  const row = data.rows[index];
  if (!row) return focus;
  const field = (key: string) => String(row[data.columns.findIndex((c) => c.name === key)] ?? "");
  const trace = field("trace_id");
  const exact = validTrace(trace);
  const time = String(row[data.columns.findIndex((c) => c.type === "timestamp")] ?? "");
  if (/^\d+$/u.test(time)) {
    const duration = field("duration");
    if (/^\d+$/u.test(duration) && BigInt(duration) > 0n) {
      return {
        ...focus,
        ...(exact ? { trace } : {}),
        span: {
          fromNs: time,
          toNs: String(BigInt(time) + BigInt(duration)),
          service: field("service"),
        },
      };
    }
    const bucket =
      /time_bucket\s*\(\s*ts\s*,\s*'(\d+)\s+(millisecond|ms|second|minute|hour)s?'\s*\)/iu.exec(
        sql,
      );
    if (bucket) {
      const unit = bucket[2]?.toLowerCase();
      const unitNs =
        unit === "hour"
          ? 3_600_000_000_000n
          : unit === "minute"
            ? 60_000_000_000n
            : unit === "second"
              ? 1_000_000_000n
              : 1_000_000n;
      return {
        bucket: {
          fromNs: time,
          toNs: String(BigInt(time) + BigInt(bucket[1] ?? "1") * unitNs),
        },
      };
    }
  }
  return exact ? { trace, ...(focus.bucket ? { bucket: focus.bucket } : {}) } : focus;
}

export function narrow(data: Rows, focus: Focus): Rows {
  const trace = data.columns.findIndex((column) => column.name === "trace_id");
  const time = data.columns.findIndex((column) => column.type === "timestamp");
  if (trace < 0) return data;
  const { bucket } = focus;
  if (!focus.trace && !bucket) return data;
  return {
    ...data,
    rows: data.rows.filter((row) => {
      if (focus.trace && row[trace] !== focus.trace) return false;
      if (!bucket || time < 0) return true;
      const stamp = String(row[time]);
      return (
        /^\d+$/u.test(stamp) &&
        BigInt(stamp) >= BigInt(bucket.fromNs) &&
        BigInt(stamp) < BigInt(bucket.toNs)
      );
    }),
  };
}
