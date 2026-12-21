import { expect, it } from "vitest";

import {
  fraction,
  instant,
  matching,
  metrics,
  requests,
  scale,
  spike,
} from "../src/dashboards/requests/overview";

const origin = 1700000000000000000n;
const defaults = { errors: false, endpoint: "", brush: null };
const { rows, window: range } = requests({
  kind: "rows",
  columns: [],
  truncated: false,
  rows: [
    [String(origin), 0, "trace", "a", "api", "GET /", "unset", null],
    [String(origin + 1n), 30, "trace", "b", "api", "GET /", "ok", "503"],
    [String(origin + 2n), 60, "trace", "c", "api", "GET /", "error", 200],
    [String(origin + 3n), 50000000000, "trace", "d", "api", "POST /export", "ok", null],
    [String(origin + 10n), 20, "trace", "e", "api", "GET /", "unset", "201"],
  ],
});

it("distinguishes missing status from success and counts either HTTP or span errors", () => {
  expect(rows.map((r) => r.outcome)).toEqual(["other", "error", "error", "success", "success"]);
  expect(matching(rows, { ...defaults, errors: true }).map((r) => r.status)).toEqual([
    "503",
    "200",
  ]);
  const totals = metrics(matching(rows, defaults), range);
  expect(totals).toMatchObject({ count: 5, errors: 2, p95: 50000000000 });
  expect(totals.bins.at(-1)).toMatchObject({ count: 1, p95: 20 });
});

it("includes every endpoint unless explicitly filtered", () => {
  expect(matching(rows, defaults)).toEqual(rows);
  expect(matching(rows, { ...defaults, endpoint: "POST /export" })).toEqual([rows[3]]);
});

it("inverts log and linear axes, including zero", () => {
  expect(scale(rows, false).position(25000000000)).toBe(0.5);
  expect(scale(rows, true).position(99999)).toBeCloseTo(6 / 11);
  for (const log of [false, true]) {
    const axis = scale(rows, log);
    for (const row of rows)
      expect(axis.value(axis.position(row.duration))).toBeCloseTo(row.duration);
  }
});

it("brushes both axes without rounding epoch timestamps to doubles", () => {
  const brush = spike(matching(rows, defaults), range);
  expect(brush).toMatchObject({ from: origin + 2n, to: origin + 4n });
  expect(instant(fraction(origin + 1n, range), range)).toBe(origin + 1n);
  expect(matching(rows, { ...defaults, brush: { ...brush, low: 31, high: 60 } })).toEqual([
    rows[2],
  ]);
});

it("uses nearest-rank p95, not the slowest request", () => {
  const sample = rows
    .slice(0, 1)
    .flatMap((row) => Array.from({ length: 20 }, (_, i) => ({ ...row, duration: i + 1 })));
  expect(metrics(sample, range).p95).toBe(19);
});
