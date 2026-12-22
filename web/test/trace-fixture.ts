import type { Attributes, Rows, SpanEvent } from "../src/dashboards/model";

export const EPOCH = 1797880696109878782n;
export const NO_PARENT = "0".repeat(16);
export const MS = 1_000_000;

export interface Recorded {
  id: string;
  parent?: string;
  /** Milliseconds from the start of the trace. */
  at: number;
  for: number;
  name?: string;
  service?: string;
  host?: string;
  pid?: number;
  kind?: string;
  status?: string;
  message?: string;
  attrs?: Attributes;
  resource?: Attributes;
  events?: { at: number; name: string; attrs?: Attributes }[];
}

const time = (ms: number) => String(EPOCH + BigInt(Math.round(ms * MS)));

/** Answers `spansSql` as the server would, in time order. */
export function spanRows(spans: readonly Recorded[], truncated = false): Rows {
  return {
    kind: "rows",
    truncated,
    columns: [],
    rows: spans
      .toSorted((a, b) => a.at - b.at)
      .map((span) => [
        time(span.at),
        Math.round(span.for * MS),
        span.name ?? span.id,
        span.service ?? "api",
        span.host ?? "",
        span.pid ?? 0,
        span.status ?? "unset",
        span.id,
        span.parent ?? NO_PARENT,
        span.kind ?? "internal",
        span.message ?? "",
        span.attrs ?? {},
        span.resource ?? {},
        (span.events ?? []).map((event): SpanEvent => ({
          ts: time(event.at),
          name: event.name,
          attrs: event.attrs ?? {},
        })),
      ]),
  };
}

export interface Logged {
  at: number;
  body: string;
  severity?: string;
  service?: string;
  span?: string;
  attrs?: Attributes;
}

export const logRows = (logs: readonly Logged[], truncated = false): Rows => ({
  kind: "rows",
  truncated,
  columns: [],
  rows: logs.map((log) => [
    time(log.at),
    log.severity ?? "info",
    log.body,
    log.service ?? "api",
    log.span ?? NO_PARENT,
    log.attrs ?? {},
  ]),
});

/**
 * A checkout across four services: a stock lookup repeated six times, a card check that fails
 * two calls down, and an images service that starts late.
 */
export const CHECKOUT: readonly Recorded[] = [
  {
    id: "root",
    at: 0,
    for: 100,
    name: "POST /checkout",
    service: "shop",
    kind: "server",
    status: "error",
    message: "checkout failed",
    attrs: { "http.response.status_code": "502", "http.route": "/checkout" },
  },
  {
    id: "call-stock",
    parent: "root",
    at: 2,
    for: 30,
    name: "POST stock",
    service: "shop",
    kind: "client",
    attrs: { "server.address": "stock:80", "url.path": "/reserve" },
  },
  {
    id: "stock",
    parent: "call-stock",
    at: 2.5,
    for: 29,
    name: "POST /reserve",
    service: "stock",
    kind: "server",
    attrs: { "url.path": "/reserve", "cart.id": "c-19" },
    resource: { "service.name": "stock", "service.version": "2.1" },
  },
  ...Array.from({ length: 6 }, (_, i) => ({
    id: `select-${i}`,
    parent: "stock",
    at: 3 + i * 4,
    for: 3,
    name: "SELECT stock",
    service: "stock",
    kind: "client",
    attrs: { "db.system": "postgresql", "item.sku": `sku-${i}` },
  })),
  {
    id: "call-pay",
    parent: "root",
    at: 35,
    for: 60,
    name: "POST payments",
    service: "shop",
    kind: "client",
    status: "error",
    message: "payments answered 502",
    host: "box-1",
  },
  {
    id: "pay",
    parent: "call-pay",
    at: 44,
    for: 50,
    name: "POST /charge",
    service: "payments",
    pid: 77,
    host: "box-1",
    kind: "server",
    status: "error",
    message: "card check failed",
    resource: { "service.name": "payments" },
  },
  {
    id: "check",
    parent: "pay",
    at: 45,
    for: 48,
    name: "check card",
    service: "payments",
    status: "error",
    message: "issuer timed out",
    events: [
      {
        at: 91,
        name: "exception",
        attrs: {
          "exception.type": "TimeoutError",
          "exception.stacktrace": 'File "pay.py", line 7\n  raise TimeoutError',
        },
      },
    ],
  },
  { id: "images", parent: "root", at: 36, for: 5, name: "resize", service: "images" },
];

export const CHECKOUT_LOGS: readonly Logged[] = [
  { at: 5, body: "reserved 6 items", service: "stock", span: "stock" },
  {
    at: 90,
    body: "issuer did not answer",
    severity: "error",
    service: "payments",
    span: "check",
    attrs: { "issuer.id": "iss-7" },
  },
  { at: 99, body: "shutting down", severity: "warn", service: "cron" },
];
