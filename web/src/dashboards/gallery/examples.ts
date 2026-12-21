import type { Frame, Result, Rows } from "../model";
import type { Projection } from "../packages/project";

function data(schema: string, rows: Rows["rows"]): Rows {
  const columns = schema.split(" ").map((field) => {
    const [name = "", type = "string", unit] = field.split(":");
    return unit ? { name, type, unit } : { name, type };
  });
  return { kind: "rows", columns, rows, truncated: false };
}

const time = (minute: number, ms = 0) =>
  String(1_800_000_000_000_000_000n + BigInt(minute * 60000 + ms) * 1000000n);
const trace = (i: number) => `a864dc90479847c4be529a09e528b1f${i}`;

function profile(spike: boolean): Result {
  const frames: Frame[] = [];
  function frame(
    parent: number | null,
    name: string,
    self: number,
    busy: number,
    baseline: number,
  ) {
    const caller = parent === null ? undefined : frames[parent];
    const key = (caller?.key ?? "") + JSON.stringify([name]);
    const cost = spike ? busy : self;
    return (
      frames.push({
        key,
        parent,
        name,
        depth: (caller?.depth ?? -1) + 1,
        self: cost,
        inclusive: cost,
        baseline,
      }) - 1
    );
  }
  const root = frame(null, "serve", 12, 18, 12);
  const checkout = frame(root, "checkout", 16, 32, 16);
  const reserve = frame(checkout, "reserve", 12, 40, 14);
  frame(reserve, "pool.acquire", 36, 264, 32);
  frame(reserve, "sql.exec", 92, 154, 96);
  frame(checkout, "authorize", 84, 125, 80);
  const search = frame(root, "search", 22, 20, 22);
  frame(search, "index.scan", 128, 78, 140);
  const encode = frame(search, "encode", 19, 25, 18);
  frame(encode, "json.write", 98, 82, 94);
  for (const f of frames.toReversed()) {
    const parent = f.parent === null ? undefined : frames[f.parent];
    if (parent) {
      parent.inclusive += f.inclusive;
      parent.baseline = (parent.baseline ?? 0) + (f.baseline ?? 0);
    }
  }
  return { kind: "tree", frames, unit: "samples", truncated: false };
}

export function example(id: Projection, spike: boolean): Result {
  const minutes = [86, 95, 81, 94, 108, 99, 105, 89, 102, 118, 110, 96, 101, 88, 92, 84].map(
    (base, i) => {
      const extra = spike ? ([54, 138, 241, 174, 203, 92, 37][i - 6] ?? 0) : 0;
      return { t: time(i), ms: base + extra, requests: 10 * base + 7 * extra };
    },
  );
  const total = minutes.reduce((n, m) => n + m.requests, 0);
  const checkout = spike ? 428 : 147;
  switch (id) {
    case "stat":
      return data("requests:int", [[total]]);
    case "line":
      return data(
        "t:timestamp value:int",
        minutes.map(({ t, requests, ms }) => [t, Math.round(requests / 5) + Math.max(0, ms - 200)]),
      );
    case "bars":
      return data(
        "t:timestamp value:int",
        minutes.map(({ t, requests }) => [t, requests]),
      );
    case "latency":
      return data(
        "t:timestamp ms:float:ms",
        minutes.map(({ t, ms }) => [t, ms]),
      );
    case "table":
    case "ranked":
    case "breakdown": {
      const routes = [
        { name: "POST /checkout", share: spike ? 38 : 20, ms: spike ? 329 : 119 },
        { name: "GET /cart", share: 23, ms: spike ? 175 : 88 },
        { name: "GET /search", share: spike ? 21 : 39, ms: spike ? 96 : 72 },
        { name: "GET /items", share: 12, ms: spike ? 61 : 43 },
      ].map(({ name, share, ms }) => ({ name, ms, n: Math.round((total * share) / 100) }));
      routes.push({
        name: "GET /health",
        ms: 4,
        n: total - routes.reduce((sum, r) => sum + r.n, 0),
      });
      if (id === "table")
        return data(
          "name requests:int p99:duration",
          routes.map(({ name, n, ms }) => [name, n, ms * 1300000]),
        );
      if (id === "ranked")
        return data(
          "label p95_ms:float:ms",
          routes.map(({ name, ms }) => [name, ms]),
        );
      return data(
        "label value:int",
        routes.toSorted((a, b) => b.n - a.n).map(({ name, n }) => [name, n]),
      );
    }
    case "heatmap":
    case "histogram": {
      const counts = new Map<number, number>();
      const rows: Rows["rows"] = [];
      for (const { t, requests, ms } of minutes) {
        // A right-skewed distribution with 95% of requests below this minute's p95.
        let seen = 0;
        for (let bucket = 0; seen < requests; bucket += 10) {
          const cumulative = 1 - Math.exp(-3 * ((bucket + 10) / ms) ** 2);
          const count = Math.round(requests * cumulative) - seen;
          if (!count) continue;
          seen += count;
          counts.set(bucket, (counts.get(bucket) ?? 0) + count);
          rows.push([t, bucket, count]);
        }
      }
      return id === "heatmap"
        ? data("t:timestamp bucket_ms:int:ms count:int", rows)
        : data("bucket_ms:int:ms count:int", [...counts]);
    }
    case "logs":
      return data("ts:timestamp severity body service trace_id", [
        [time(8, checkout), "INFO", "Order confirmed", "api", trace(1)],
        [time(8, checkout - 35), "INFO", "Payment authorized", "billing", trace(1)],
        [
          time(8, spike ? 105 : 70),
          spike ? "ERROR" : "INFO",
          spike ? "Pool timeout" : "Stock reserved",
          "stock",
          trace(1),
        ],
        [
          time(8, 43),
          spike ? "WARN" : "DEBUG",
          spike ? "Pool saturated" : "Pool ready",
          "stock",
          trace(1),
        ],
        [time(8), "INFO", "Checkout started", "api", trace(1)],
      ]);
    case "traces":
      return data("ts:timestamp duration:duration trace_id service name", [
        [time(8), checkout * 1e6, trace(1), "api", "POST /checkout"],
        [time(10), spike ? 293e6 : 124e6, trace(2), "api", "GET /cart"],
        [time(9), spike ? 163e6 : 98e6, trace(3), "api", "GET /search"],
        [time(7), 54e6, trace(4), "api", "GET /items"],
      ]);
    case "timeline":
    case "waterfall": {
      const span = (
        start: number,
        end: number,
        name: string,
        service: string,
        key: number,
        parent: number | null,
        status = "ok",
      ) => [
        time(8, start),
        (end - start) * 1e6,
        name,
        service,
        status,
        trace(1),
        String(key).padStart(16, "0"),
        parent === null ? null : String(parent).padStart(16, "0"),
      ];
      const spans = [
        span(checkout - 32, checkout - 4, "publish", "orders", 6, 1),
        span(spike ? 270 : 74, checkout - 35, "authorize", "billing", 5, 1),
        ...(spike ? [span(118, 258, "retry SELECT", "db", 4, 2)] : []),
        span(28, spike ? 105 : 63, "SELECT stock", "db", 3, 2, spike ? "error" : "ok"),
        span(12, spike ? 265 : 70, "reserve", "stock", 2, 1),
        span(0, checkout, "POST /checkout", "api", 1, null),
      ];
      return id === "timeline"
        ? data(
            "ts:timestamp duration:duration label service status",
            spans.map((s) => s.slice(0, 5)),
          )
        : data(
            "ts:timestamp duration:duration name service status trace_id span_id parent_id",
            spans,
          );
    }
    case "flame":
    case "differential":
    case "tree":
    case "functions":
    case "comparison":
      return profile(spike);
  }
}
