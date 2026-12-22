import * as fc from "fast-check";
import { describe, expect, it } from "vitest";

import { flatCell } from "../src/dashboards/model";
import { decodeRows } from "../src/dashboards/sql";
import { isOwn, ownCode } from "../src/dashboards/trace/code";
import {
  type Filters,
  foldedRuns,
  match,
  matchLogs,
  NO_FILTERS,
  rowsOf,
} from "../src/dashboards/trace/filter";
import {
  cutLogs,
  gaps,
  type Line,
  readLogs,
  readTrace,
  requestTime,
  type Span,
  type Trace,
} from "../src/dashboards/trace/model";
import { since, ticks } from "../src/dashboards/trace/ruler";
import {
  CHECKOUT,
  CHECKOUT_LOGS,
  EPOCH,
  logRows,
  MS,
  type Recorded,
  spanRows,
} from "./trace-fixture";

function traceOf(spans: readonly Recorded[]): Trace {
  const trace = readTrace(spanRows(spans));
  if (!trace) throw new Error("no trace");
  return trace;
}

const spanOf = (trace: Trace, id: string): Span => {
  const span = trace.spans.find((each) => each.id === id);
  if (!span) throw new Error(`no span ${id}`);
  return span;
};
const lineOf = (trace: Trace, id: string): Line => {
  const line = trace.lineOf.get(spanOf(trace, id));
  if (!line) throw new Error(`no row for ${id}`);
  return line;
};

const label = (line: Line) =>
  line.kind === "run" ? `${line.name} ×${line.children.length}` : line.name;

/** Rows as indented text, with the ones only kept for their children in brackets. */
function listing(
  trace: Trace,
  filters: Partial<Filters> = {},
  selected: Line = lineOf(trace, "root"),
) {
  const logs = readLogs(logRows(CHECKOUT_LOGS), trace);
  const found = match(trace, logs, { ...NO_FILTERS, ...filters });
  return rowsOf(trace, found, foldedRuns(trace, found, selected)).map(
    ({ line, depth }) =>
      " ".repeat(depth) + (found && !found.lines.has(line) ? `(${label(line)})` : label(line)),
  );
}

describe("reading a trace", () => {
  const trace = traceOf(CHECKOUT);

  it("folds repeated calls and joins a call with its answer", () => {
    expect(listing(trace)).toEqual([
      "POST /checkout",
      " POST /reserve",
      "  SELECT stock ×6",
      " POST payments",
      "  POST /charge",
      "   check card",
      " resize",
    ]);
    const joined = lineOf(trace, "stock");
    expect(joined).toBe(lineOf(trace, "call-stock"));
    expect(joined).toMatchObject({ service: "stock", start: 2 * MS, duration: 30 * MS });
    expect(trace.runs[0]).toMatchObject({ sequential: true, duration: 18 * MS });
  });

  it("counts only the errors nothing below explains", () => {
    expect(trace.errors.map((span) => span.id)).toEqual(["check"]);
    expect(trace.services.map(({ name, spans, errors }) => [name, spans, errors])).toEqual([
      ["payments", 2, 1],
      ["stock", 7, 0],
      ["shop", 3, 0],
      ["images", 1, 0],
    ]);
  });

  it("follows what the request waited for", () => {
    expect(trace.path.map(({ span, from, to }) => [span.id, from / MS, to / MS])).toEqual([
      ["root", 0, 2],
      ["call-stock", 2, 2.5],
      ["stock", 2.5, 3],
      ...Array.from({ length: 6 }, (_, i) => [
        [`select-${i}`, 3 + 4 * i, 6 + 4 * i],
        ["stock", 6 + 4 * i, i < 5 ? 7 + 4 * i : 31.5],
      ]).flat(),
      ["call-stock", 31.5, 32],
      ["root", 32, 35],
      ["call-pay", 35, 44],
      ["pay", 44, 45],
      ["check", 45, 93],
      ["pay", 93, 94],
      ["call-pay", 94, 95],
      ["root", 95, 100],
    ]);
    expect(trace.services[0]?.share).toBeCloseTo(0.5);
  });

  it("reads attributes, events and exact times", () => {
    const span = spanOf(trace, "check");
    expect(span.events).toEqual([expect.objectContaining({ at: 91 * MS, name: "exception" })]);
    expect(trace.epoch).toBe(EPOCH);
    expect(trace.root.http).toBe("502");
    expect(requestTime(trace)).toBe(100 * MS);
  });

  it("times the request, not the work it left running", () => {
    const later = traceOf([
      { id: "root", at: 0, for: 10 },
      { id: "async", parent: "root", at: 5, for: 100 },
    ]);
    expect(requestTime(later)).toBe(10 * MS);
    expect(later.end).toBe(105 * MS);
    expect(later.path.map(({ span }) => span.id)).toEqual(["root"]);
  });

  it("adds up a trace whose first span has not arrived", () => {
    const partial = traceOf([
      { id: "a", parent: "missing", at: 0, for: 10 },
      { id: "b", parent: "missing", at: 20, for: 5 },
    ]);
    expect(partial.incomplete).toBe(true);
    expect(requestTime(partial)).toBe(25 * MS);
    expect(partial.path.map(({ span }) => span.id)).toEqual(["a", "b"]);
    expect(partial.services[0]?.share).toBeCloseTo(1);
  });

  it("keeps every span of cycles, repeated IDs and lost parents", () => {
    const odd = traceOf([
      { id: "child", parent: "orphan", at: 0, for: 1 },
      { id: "orphan", parent: "missing", at: 1, for: 1 },
      { id: "a", parent: "b", at: 2, for: 0 },
      { id: "b", parent: "a", at: 3, for: 0 },
      { id: "self", parent: "self", at: 4, for: 0 },
      { id: "self", parent: "self", at: 5, for: 0 },
    ]);
    expect(odd.incomplete).toBe(true);
    const rows = rowsOf(odd, null, new Set());
    expect(rows.map(({ line, depth }) => [line.id, depth])).toEqual([
      ["orphan", 0],
      ["child", 1],
      ["a", 0],
      ["b", 1],
      ["self", 0],
      ["self-5", 1],
    ]);
  });

  it("reads nothing from no spans, and says when some were left out", () => {
    expect(readTrace(spanRows([]))).toBeUndefined();
    expect(readTrace(spanRows([{ id: "a", at: 0, for: 1 }], true))?.truncated).toBe(true);
    const many = Array.from({ length: 5001 }, (_, i) => ({ id: `s${i}`, at: i, for: 1 }));
    const cut = readTrace(spanRows(many));
    expect(cut?.spans).toHaveLength(5000);
    expect(cut?.truncated).toBe(true);
    const logs = Array.from({ length: 2001 }, (_, i) => ({ at: i, body: "x" }));
    expect(cutLogs(logRows(logs))).toBe(true);
    expect(cutLogs(logRows(logs.slice(1)))).toBe(false);
    expect(readLogs(logRows(logs), traceOf(CHECKOUT))).toHaveLength(2000);
  });
});

describe("a call and its answer", () => {
  const pair = (call: Partial<Recorded>, answer: Partial<Recorded>) =>
    traceOf([
      { id: "c", at: 0, for: 100, service: "web", kind: "client", ...call },
      { id: "s", parent: "c", at: 1, for: 98, service: "db", kind: "server", ...answer },
    ]);
  const joined = (trace: Trace) => lineOf(trace, "c") === lineOf(trace, "s");
  const box = { host: "box" };

  it("share a row only when they agree", () => {
    expect(joined(pair({}, {}))).toBe(true);
    expect(joined(pair({}, { status: "error" }))).toBe(false);
    expect(joined(pair({}, { for: 80 }))).toBe(false);
    expect(joined(pair({}, { at: 5 }))).toBe(false);
    expect(joined(pair({}, { kind: "internal" }))).toBe(false);
    expect(
      joined(
        traceOf([
          { id: "c", at: 0, for: 10, kind: "client" },
          { id: "s", parent: "c", at: 0, for: 10, kind: "server" },
          { id: "retry", parent: "c", at: 0, for: 10, kind: "server" },
        ]),
      ),
    ).toBe(false);
  });

  it("explains gaps, unless two clocks could cause them", () => {
    const notes = (call: Partial<Recorded>, answer: Partial<Recorded>) =>
      gaps(spanOf(pair(call, answer), "c"));
    expect(notes(box, { ...box, at: 21.5, for: 78 })).toEqual(["21.5 ms before db started"]);
    expect(notes({}, { at: 8, for: 80 })).toEqual(["12 ms after db finished"]);
    expect(notes({}, { at: 8, for: 90 })).toEqual([]);
    expect(notes({}, { at: 1, for: 200 })).toEqual(["db kept going for 101 ms after web gave up"]);
    expect(notes({}, { at: 60, for: 90 })).toEqual(["60 ms before db started"]);
    expect(notes(box, { ...box, at: 60, for: 90 })).toEqual([
      "60 ms before db started",
      "db kept going for 50 ms after web gave up",
    ]);
  });
});

describe("filters", () => {
  const trace = traceOf(CHECKOUT);
  const logs = readLogs(logRows(CHECKOUT_LOGS), trace);
  const bodies = (filters: Partial<Filters>) =>
    matchLogs(trace, logs, { ...NO_FILTERS, ...filters }).map((log) => log.body);

  it("keep the rows above a match", () => {
    expect(listing(trace, { services: new Set(["images"]) })).toEqual([
      "(POST /checkout)",
      " resize",
    ]);
    expect(listing(trace, { errors: true })).toEqual([
      "POST /checkout",
      " POST payments",
      "  POST /charge",
      "   check card",
    ]);
    expect(listing(trace, { text: "no such thing" })).toEqual([]);
  });

  it("open a run they match in part, and leave a whole one folded", () => {
    expect(listing(trace, { text: "SKU-3" })).toEqual([
      "(POST /checkout)",
      " (POST /reserve)",
      "  SELECT stock ×6",
      "   SELECT stock",
    ]);
    expect(listing(trace, { services: new Set(["stock"]) })).toEqual([
      "(POST /checkout)",
      " POST /reserve",
      "  SELECT stock ×6",
    ]);
  });

  it("find names, messages, IDs, attributes, events and logs", () => {
    const found = (text: string) =>
      [...(match(trace, logs, { ...NO_FILTERS, text })?.spans ?? [])].map((span) => span.id);
    expect(found("resize")).toEqual(["images"]);
    expect(found("ISSUER TIMED")).toEqual(["check"]);
    expect(found("call-pay")).toEqual(["call-pay"]);
    expect(found("c-19")).toEqual(["stock"]);
    expect(found("pay.py")).toEqual(["check"]);
    expect(found("reserved 6")).toEqual(["stock"]);
    expect(match(trace, logs, { ...NO_FILTERS, text: "  " })).toBeNull();
  });

  it("apply to logs too", () => {
    expect(bodies({})).toHaveLength(3);
    expect(bodies({ services: new Set(["cron"]) })).toEqual(["shutting down"]);
    expect(bodies({ errors: true })).toEqual(["issuer did not answer"]);
    expect(bodies({ critical: true })).toEqual(["reserved 6 items", "issuer did not answer"]);
    expect(bodies({ text: "ISS-7" })).toEqual(["issuer did not answer"]);
  });

  it("drop spans the path only grazes", () => {
    expect(listing(trace, { critical: true })).not.toContain(" resize");
    const grazed = traceOf([
      { id: "root", at: 0, for: 5000 },
      { id: "blip", parent: "root", at: 10, for: 1 },
    ]);
    expect(listing(grazed, { critical: true })).toEqual(["root"]);
  });
});

it("never folds the run the selection is in", () => {
  const trace = traceOf(CHECKOUT);
  expect(listing(trace, {}, lineOf(trace, "select-2"))).toHaveLength(13);
});

/** Any trace, with parents before, after, missing or in a cycle. */
const anyTrace = fc
  .array(
    fc.record({
      parent: fc.nat(40),
      at: fc.nat(500),
      for: fc.nat(300),
      name: fc.constantFrom("read", "write"),
      service: fc.constantFrom("a", "b", "c", "d", "e", "f", "g", "h"),
      kind: fc.constantFrom("client", "server", "internal"),
      status: fc.constantFrom("ok", "unset", "error"),
    }),
    { minLength: 1, maxLength: 40 },
  )
  .map((spans) =>
    traceOf(
      spans.map(({ parent, ...span }, i) => ({
        ...span,
        id: `s${i}`,
        ...(parent < 38 ? { parent: `s${parent}` } : {}),
      })),
    ),
  );
const anyFilters: fc.Arbitrary<Filters> = fc.record({
  services: fc.uniqueArray(fc.constantFrom("a", "b", "c")).map((names) => new Set(names)),
  errors: fc.boolean(),
  critical: fc.boolean(),
  text: fc.constantFrom("", "read", "s1"),
});

const lineSpans = (line: Line): Span[] => {
  if (line.kind === "run") return [];
  return line.caller ? [line.caller, line.span] : [line.span];
};

describe("any trace", () => {
  it("shows every span in exactly one row, under the rows above it", () => {
    fc.assert(
      fc.property(anyTrace, (trace) => {
        const rows = rowsOf(trace, null, new Set());
        const shown = rows.flatMap(({ line }) => lineSpans(line));
        expect(shown).toHaveLength(trace.spans.length);
        expect(new Set(shown)).toEqual(new Set(trace.spans));
        expect(new Set(rows.map(({ line }) => line.id)).size).toBe(rows.length);
        for (const { line, depth, index } of rows) {
          const above = rows.slice(0, index).findLast((row) => row.depth < depth);
          expect(above?.line ?? null).toBe(line.parent);
        }
      }),
    );
  });

  it("has a critical path without gaps or overlaps, as long as the request", () => {
    fc.assert(
      fc.property(anyTrace, (trace) => {
        for (const [i, step] of trace.path.entries()) {
          expect(step.to).toBeGreaterThan(step.from);
          expect(step.from).toBeGreaterThanOrEqual(trace.path[i - 1]?.to ?? 0);
        }
        const waited = trace.path.reduce((sum, { from, to }) => sum + to - from, 0);
        const { root } = trace;
        if (root.parent === "0".repeat(16)) {
          expect(waited).toBe(root.duration);
          expect(trace.path[0]?.from ?? root.start).toBe(root.start);
        } else expect(waited).toBeLessThanOrEqual(trace.end);
        const shares = trace.services.reduce((sum, { share }) => sum + share, 0);
        expect(shares).toBeCloseTo(waited > 0 ? 1 : 0);
      }),
    );
  });

  it("filters to rows that match or lead to one, all of them reachable", () => {
    fc.assert(
      fc.property(anyTrace, anyFilters, (trace, filters) => {
        const found = match(trace, [], filters);
        const selected = trace.lineOf.get(trace.root);
        if (!found || !selected) return;
        const rows = rowsOf(trace, found, foldedRuns(trace, found, selected));
        for (const { line } of rows) expect(found.kept.has(line)).toBe(true);

        const all = new Set(rowsOf(trace, found, new Set()).map(({ line }) => line));
        for (const span of found.spans) {
          const line = trace.lineOf.get(span);
          expect(line && all.has(line)).toBe(true);
          expect(!filters.errors || span.error).toBe(true);
          expect(filters.services.size === 0 || filters.services.has(span.service)).toBe(true);
        }
        for (const line of all) {
          expect(found.lines.has(line) || line.children.some((child) => all.has(child))).toBe(true);
        }
      }),
    );
  });

  it("gives six services a color and the rest one gray", () => {
    fc.assert(
      fc.property(anyTrace, (trace) => {
        const own = trace.services.slice(0, 6).map(({ color }) => color);
        expect(new Set(own).size).toBe(own.length);
        expect(own).not.toContain("var(--service-0)");
        for (const { color } of trace.services.slice(6)) expect(color).toBe("var(--service-0)");
      }),
    );
  });
});

describe("the ruler", () => {
  it("marks round times", () => {
    expect(ticks({ from: 0, to: 412 * MS }, 6).map((t) => t.label)).toEqual([
      "0",
      "100 ms",
      "200 ms",
      "300 ms",
      "400 ms",
    ]);
    expect(ticks({ from: 100.2 * MS, to: 100.8 * MS }, 3).map((t) => t.label)).toEqual([
      "100.2 ms",
      "100.4 ms",
      "100.6 ms",
      "100.8 ms",
    ]);
    expect(ticks({ from: 0, to: 0 }, 6)).toEqual([]);
    expect([since(0), since(-2 * MS), since(1500)]).toEqual(["+0 ms", "-2 ms", "+1.5 µs"]);
  });

  it("marks any window with a few different labels inside it", () => {
    fc.assert(
      fc.property(fc.nat(1e12), fc.integer({ min: 100, max: 1e12 }), (from, width) => {
        const marks = ticks({ from, to: from + width }, 6);
        expect(marks.length).toBeGreaterThan(0);
        expect(marks.length).toBeLessThanOrEqual(7);
        expect(new Set(marks.map((mark) => mark.label)).size).toBe(marks.length);
        for (const { at } of marks) {
          expect(at).toBeGreaterThanOrEqual(from * (1 - 1e-12));
          expect(at).toBeLessThanOrEqual((from + width) * (1 + 1e-12));
        }
      }),
    );
  });
});

describe("your code", () => {
  const at = (file: string | null, module: string | null = null, kind = "function") =>
    isOwn({ name: "f", kind, file, module, line: 1 });

  it("goes by where a frame comes from", () => {
    expect(at("/srv/shop/checkout.py")).toBe(true);
    expect(at("/home/me/go/src/github.com/acme/shop/main.go", "/srv/shop")).toBe(true);
    expect(at(null, "/srv/shop/bin/checkout")).toBe(true);
    for (const file of [
      "/usr/lib/python3.14/threading.py",
      "/venv/lib/python3.14/site-packages/flask/app.py",
      "<frozen importlib._bootstrap>",
      "/rustc/abc/library/core/src/iter.rs",
      "/home/me/.cargo/registry/src/index/tokio-1.0/src/lib.rs",
      "/srv/app/node_modules/express/index.js",
      "node:internal/timers",
      "/usr/local/go/src/net/http/server.go",
      "/root/go/pkg/mod/github.com/x/y@v1/z.go",
    ]) {
      expect(at(file), file).toBe(false);
    }
    for (const module of ["/lib/libc.so.6", "/opt/python3.14", "[kernel]", "/usr/bin/node"]) {
      expect(at(null, module), module).toBe(false);
    }
    expect(at("/srv/a.py", null, "truncation")).toBe(false);
    expect(at(null)).toBe(false);
  });

  it("goes by the name when a build has no files", () => {
    const named = (name: string, file: string | null = null) =>
      isOwn({ name, kind: "function", file, module: "/srv/shop", line: null });
    for (const name of [
      "shop::cart::total",
      "<shop::Cart as core::fmt::Debug>::fmt",
      "main",
      "http_api::serve",
      "stdlib_wrapper::run",
      "some_unknown_crate::go",
    ]) {
      expect(named(name), name).toBe(true);
    }
    for (const name of [
      "std::panicking::catch_unwind::<shop::Cart>",
      "<alloc::vec::Vec<shop::Cart> as core::ops::drop::Drop>::drop",
      "<std::sys::thread::unix::Thread>::new::thread_start",
      "<&mut tokio::runtime::Handle>::spawn",
      "<dyn core::any::Any>::is",
      "futures_util::stream::poll",
      "<[shop::Cart]>::sort",
      "<str>::trim",
      "<u64 as core::fmt::Display>::fmt",
      "__rust_try",
      "start_thread",
    ]) {
      expect(named(name), name).toBe(false);
    }
    expect(named("std::looks_like_a_library", "/srv/shop/main.cpp")).toBe(true);
  });

  const frame = (name: string, parent: number | null, self: number) => ({
    key: name,
    name,
    parent,
    depth: 0,
    self,
    inclusive: 0,
  });

  it("gives a library's time to the code that called it", () => {
    const tree = {
      kind: "tree" as const,
      unit: "ns",
      truncated: false,
      frames: [
        frame("bootstrap", null, 1),
        frame("main", 0, 2),
        frame("json", 1, 4),
        frame("hook", 2, 8),
        frame("retry", 1, 16),
        frame("hook", 4, 32),
      ],
    };
    const libraries = new Set(["bootstrap", "json", "retry"]);
    const own = ownCode(tree, (i) => !libraries.has(tree.frames[i]?.name ?? ""));
    expect(own?.frames.map((f) => [f.name, f.parent, f.depth, f.self, f.inclusive])).toEqual([
      ["main", null, 0, 22, 62],
      ["hook", 0, 1, 40, 40],
    ]);
    expect(ownCode(tree, () => false)).toBeNull();
  });
});

describe("maps and events in SQL answers", () => {
  const decode = (value: unknown) =>
    decodeRows(JSON.stringify({ columns: [{ name: "x", type: "map" }], rows: [[value]] }), true)
      .rows[0]?.[0];
  const event = { ts: 5, name: "retry", attrs: { a: "1" } };

  it("are read whole, and show as JSON elsewhere", () => {
    expect(decode({ a: "1" })).toEqual({ a: "1" });
    expect(decode([event])).toEqual([event]);
    expect(flatCell({ a: "1" })).toBe('{"a":"1"}');
    expect(flatCell([event])).toBe(JSON.stringify([event]));
    expect(flatCell(["a", "b"])).toEqual(["a", "b"]);
    expect(flatCell(null)).toBeNull();
  });

  it("are refused when malformed", () => {
    for (const value of [{ a: 1 }, [{ ts: 1, name: "x" }], [event, "x"], [[1]]]) {
      expect(() => decode(value)).toThrow("Invalid SQL row");
    }
  });
});
