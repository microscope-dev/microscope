import { untrack } from "solid-js";

import { ApiError, failure, isRecord, reportUnauthorized } from "../api";
import { fleetBody } from "../fleet/body";
import { bounds, DEFAULT_RANGE } from "../time/range";
import { zone } from "../time/zone";
import type { TimeRange } from "../url";
import type { Attributes, Cell, Rows, SpanEvent } from "./model";

export interface Scope {
  org: number;
  compare?: { kind: "previous_version" | "rest_of_group" } | { kind: "shift"; offset_secs: number };
  seconds?: number;
  /** From midnight until now, instead of a number of seconds. */
  today?: boolean;
  /** When someone paused a range that ends now, in epoch milliseconds. */
  pausedMs?: number;
  runStartNs?: string;
  project?: number;
  machine?: number;
  service?: string;
  environment?: string;
  trace?: string;
  fromNs?: string;
  toNs?: string;
}

function parse(text: string): unknown {
  // The hosted CLI protocol uses integer JSON tokens, including nanosecond timestamps.
  return JSON.parse(text, (_: string, value: unknown, context?: { source?: string }) => {
    if (typeof value !== "number" || !Number.isInteger(value) || Number.isSafeInteger(value))
      return value;
    if (!context?.source) throw new Error("Browser cannot read 64-bit timestamps losslessly");
    return context.source;
  });
}

const attributes = (value: unknown): value is Attributes =>
  isRecord(value) && Object.values(value).every((item) => typeof item === "string");

const spanEvent = (value: unknown): value is SpanEvent =>
  isRecord(value) &&
  (typeof value.ts === "string" || typeof value.ts === "number") &&
  typeof value.name === "string" &&
  attributes(value.attrs);

function cell(value: unknown): value is Cell {
  return (
    value === null ||
    typeof value === "boolean" ||
    typeof value === "string" ||
    typeof value === "number" ||
    (Array.isArray(value)
      ? value.every((item) => typeof item === "string") || value.every((item) => spanEvent(item))
      : attributes(value))
  );
}

export function decodeRows(text: string, local: boolean): Rows {
  const lines = local ? [text] : text.trimEnd().split("\n");
  const meta = parse(lines[0] ?? "");
  if (
    !isRecord(meta) ||
    (!local && (meta.type !== "meta" || meta.schema_version !== 1)) ||
    !Array.isArray(meta.columns)
  )
    throw new Error("Invalid SQL metadata");
  const columns = meta.columns.map((column: unknown) => {
    if (!isRecord(column) || typeof column.name !== "string" || typeof column.type !== "string")
      throw new Error("Invalid SQL column");
    return { name: column.name, type: column.type };
  });
  function row(values: unknown): Cell[] {
    if (
      !Array.isArray(values) ||
      values.length !== columns.length ||
      !values.every((v: unknown) => cell(v))
    )
      throw new Error("Invalid SQL row");
    return values;
  }
  const rows: Cell[][] = [];
  if (local) {
    if (!Array.isArray(meta.rows)) throw new Error("Missing SQL rows");
    for (const values of meta.rows) rows.push(row(values));
  } else {
    for (let i = 1; i < lines.length; i++) {
      const record = parse(lines[i] ?? "");
      if (!isRecord(record) || record.type !== "row") throw new Error("Unexpected SQL response");
      rows.push(row(record.values));
    }
  }
  const window = isRecord(meta.window)
    ? { fromNs: String(meta.window.from_ns), toNs: String(meta.window.to_ns) }
    : {};
  return { kind: "rows", columns, rows, ...window, truncated: meta.truncated === true };
}

export async function sqlRequest(
  local: boolean,
  scope: Scope,
  sql: string,
  signal: AbortSignal,
  explain = false,
) {
  if (scope.machine !== undefined)
    throw new Error("SQL cannot filter by machine. Select a project instead.");
  const { org, project, service, environment } = scope;
  const { fromNs, toNs } = windowFor(scope);
  const path = local ? `/api/run/${explain ? "explain" : "query"}` : "/api/query/sql";
  const body = fleetBody({
    sql,
    service,
    environment,
    trace_id: scope.trace,
    ...(local
      ? { from_ns: fromNs, to_ns: toNs }
      : {
          org: org ? String(org) : undefined,
          project,
          explain,
          from_ns: fromNs === undefined ? undefined : BigInt(fromNs),
          to_ns: toNs === undefined ? undefined : BigInt(toNs),
        }),
  });
  const response = await fetch(path, {
    method: "POST",
    signal,
    headers: { "Content-Type": "application/json" },
    body,
  });
  if (response.status === 401) reportUnauthorized();
  if (!response.ok) throw await failure(response, "Query");
  return response.text();
}

/** The time a scope covers, the last hour unless it says. */
export function rangeOf({ fromNs, toNs, seconds, today }: Scope): TimeRange {
  if (fromNs && toNs)
    return {
      kind: "absolute",
      startMs: Number(BigInt(fromNs) / 1_000_000n),
      endMs: Number(BigInt(toNs) / 1_000_000n),
    };
  if (today) return { kind: "today" };
  return seconds ? { kind: "relative", seconds } : DEFAULT_RANGE;
}

export function windowFor(scope: Scope) {
  if ((!scope.seconds && !scope.today) || scope.fromNs !== undefined) return scope;
  const { from, to } = bounds(rangeOf(scope), scope.pausedMs ?? Date.now(), untrack(zone));
  return { fromNs: `${from}000000`, toNs: `${to}000000` };
}

export const previousHour = { kind: "shift", offset_secs: 3600 } as const;

export function sqlReader() {
  const worker = new Worker(new URL("./sql.worker.ts", import.meta.url), { type: "module" });
  let next = 0;
  async function read(local: boolean, scope: Scope, sql: string, signal: AbortSignal) {
    const text = await sqlRequest(local, scope, sql, signal);
    signal.throwIfAborted();
    const id = ++next;
    return new Promise<Rows>((resolve, reject) => {
      const events = new AbortController();
      signal.addEventListener(
        "abort",
        () => {
          events.abort();
          reject(signal.reason);
        },
        { once: true, signal: events.signal },
      );
      worker.addEventListener(
        "error",
        () => {
          events.abort();
          reject(new ApiError(0, "SQL decoder stopped"));
        },
        { signal: events.signal },
      );
      worker.addEventListener(
        "message",
        (event: MessageEvent<{ id: number; result: Rows; error?: string }>) => {
          if (event.data.id !== id) return;
          events.abort();
          if (event.data.error) reject(new Error(event.data.error));
          else resolve(event.data.result);
        },
        { signal: events.signal },
      );
      worker.postMessage({ id, text, local }, []);
    });
  }
  return { read, dispose: () => worker.terminate() };
}
