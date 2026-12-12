import { createHash } from "node:crypto";
import { runInNewContext } from "node:vm";

import { expect, test } from "vitest";

import type { Result, Rows, Tree, View } from "../src/dashboards/model";
import { approve, latencyBudget, marks, prepare } from "../src/dashboards/packages";
import { validate } from "../src/visualize/picture";

function data(schema: string, rows: Rows["rows"]): Rows {
  const columns = schema.split(" ").map((key) => {
    const [name = "", type = "string"] = key.split(":");
    return { name, type };
  });
  return { kind: "rows", columns, rows, truncated: false };
}

const profile: Tree = {
  kind: "tree",
  unit: "samples",
  truncated: false,
  frames: [
    { key: "root", parent: null, name: "main", depth: 0, self: 1, inclusive: 10, baseline: 10 },
    { key: "left", parent: 0, name: "a", depth: 1, self: 3, inclusive: 3, baseline: 4 },
    { key: "right", parent: 0, name: "b", depth: 1, self: 6, inclusive: 6, baseline: 5 },
  ],
};
const logs = data(
  "ts:timestamp severity body trace_id",
  Array.from({ length: 1000 }, (_, i) => [i, "error", `event ${i}`, "private"]),
);
const series = data("t:timestamp ms:float", [
  [2, 310],
  [1, null],
  [0, 200],
]);
const spans = data("ts:timestamp duration:duration name span_id parent_id trace_id", [
  ["1800000000000000001", "3", "child", "c", "p", "t"],
  ["1800000000000000000", "10", "parent", "p", null, "t"],
  ["1800000000000000003", "2", "orphan", "o", "absent", "t"],
]);

// Execute only the scripts shipped with the test build. Clone across realms like postMessage.
function draw(view: View, result: Result, width = 300, offset = 0, height = 90) {
  const frame = prepare(view, result, width, offset, height);
  let picture: unknown;
  const theme = { ink: "black", bad: "red", good: "green", accent: "blue", series: ["orange"] };
  runInNewContext(frame.code.source, {
    microscope: {
      theme,
      draw(fn: (input: unknown, context: { width: number }) => unknown) {
        picture = fn(frame.input, { width });
      },
    },
  });
  expect(frame.indices.length).toBe(frame.input.rows.length);
  return { ...frame, picture: validate(structuredClone(picture), frame.indices.length) };
}

test("every package emits a validated, selectable picture", () => {
  const bins = data("t:timestamp bucket:int count:int", [
    [1, 5, 0],
    [2, 5, 5],
    [2, 1, 8],
  ]);
  const ranked = data("name n:int", [
    ["left", 3],
    ["right", 8],
  ]);
  const fixtures: Record<string, Result> = {
    table: logs,
    logs,
    stat: data("n:int", [[1]]),
    line: series,
    bars: series,
    latency: series,
    ranked,
    breakdown: ranked,
    histogram: bins,
    heatmap: bins,
    waterfall: spans,
    timeline: spans,
    traces: spans,
    tree: profile,
    flame: profile,
    comparison: profile,
    differential: profile,
    functions: profile,
  };
  expect(Object.keys(fixtures).toSorted()).toEqual(marks.toSorted());
  for (const [mark, result] of Object.entries(fixtures)) {
    const { picture } = draw(mark, result);
    expect(picture.bands?.length, mark).toBeGreaterThan(0);
    expect(picture.caption, mark).toBeTruthy();
  }
});

test("projections bind aliases exactly and never forward irrelevant values", () => {
  const input = data("other:int t:timestamp ms:float secret", [[777, 1, 15, "private"]]);
  expect(() => prepare("line", input, 300, 0, 50)).toThrow(/ambiguous.*fields.value/u);
  expect(() => prepare({ mark: "line", fields: { value: "gone" } }, input, 300, 0, 50)).toThrow(
    /gone/u,
  );
  const frame = draw({ mark: "line", fields: { time: "t", value: "ms" } }, input);
  expect(frame.input.rows).toEqual([{ time: 1, value: 15, x: 0 }]);
  expect(() => prepare("flame", input, 300, 0, 50)).toThrow(/tree/u);
  expect(() => prepare("latency", data("t:int bytes:int", []), 300, 0, 50)).toThrow(/ms/u);
  expect(draw("stat", data("n:int", [[null]])).picture.caption).toBe("No value");
});

test("scroll windows include partial rows and clip hit tests", () => {
  for (const mark of ["table", "logs"]) {
    const frame = draw(mark, logs, 200, 2404, 48);
    expect(frame.indices).toEqual([100, 101, 102]);
    expect(frame.height).toBe(24000);
    expect(frame.picture.bands?.map((b) => [b.top, b.end])).toEqual([
      [0, 20],
      [20, 44],
      [44, 48],
    ]);
    if (mark === "logs") expect(JSON.stringify(frame.input)).not.toContain("private");
  }
});

test("line envelopes retain single spikes, gaps, and original row references", () => {
  const dense = data(
    "ts:timestamp n:int",
    Array.from({ length: 10000 }, (_, i) => [
      i,
      i === 461 ? null : i === 101 ? 100 : 5,
    ]).toReversed(),
  );
  const { indices, input } = draw("line", dense, 100);
  expect(indices.length).toBeLessThan(420);
  expect(indices).toContain(9999 - 101);
  expect(indices).toContain(9999 - 461);
  expect(input.rows).toEqual(
    indices.map((i) => ({ time: 9999 - i, x: 9999 - i, value: dense.rows[i]?.[1] })),
  );
  const { picture } = draw("line", series);
  expect(picture.shapes.some((s) => s.type === "line")).toBe(false);
  expect(picture.bands?.[0]?.spans).toEqual([
    [0, 100, 0],
    [200, 300, 2],
  ]);
});

test("waterfalls nest out-of-order children and preserve nanosecond overlap", () => {
  const { indices, picture } = draw("waterfall", spans, 100);
  expect(indices).toEqual([1, 0, 2]);
  expect(picture.bands?.[1]?.spans).toEqual([[10, 40, 1]]);
  expect(JSON.stringify(picture)).toContain("Missing parent");
});

test("zoom and depth slicing preserve host frame indices without exposing keys", () => {
  const frame = draw("flame", profile, 100, 22, 22);
  expect(frame.indices).toEqual([1, 2]);
  expect(frame.picture.bands?.[0]?.spans).toEqual([
    [0, 30, 0],
    [30, 90, 1],
  ]);
  expect(JSON.stringify(frame.input)).not.toContain("right");
  const zoom = draw({ mark: "flame", focus: "right" }, profile, 100);
  expect(zoom.indices).toEqual([2]);
  expect(zoom.picture.bands?.[0]?.spans).toEqual([[0, 100, 0]]);
  const dense = Array.from({ length: 10000 }, (_, i) => ({
    key: String(i),
    name: "x",
    parent: null,
    depth: 0,
    self: 1,
    inclusive: 1,
  }));
  const pixels = draw("flame", { ...profile, frames: dense }, 1200);
  expect(pixels.indices).toHaveLength(1200);
  expect(pixels.picture.shapes[0]?.type).toBe("image");
});

test("functions merge matching identities across callers, not names or recursive inclusive costs", () => {
  const result: Tree = {
    ...profile,
    frames: [
      { key: '["f",1]', parent: null, name: "f", depth: 0, self: 1, inclusive: 4 },
      { key: '["f",1]["f",1]', parent: 0, name: "f", depth: 1, self: 3, inclusive: 3 },
      { key: '["f",2]', parent: null, name: "f", depth: 0, self: 2, inclusive: 7 },
      { key: '["f",2]["f",1]', parent: 2, name: "f", depth: 1, self: 5, inclusive: 5 },
    ],
  };
  const frame = draw("functions", result);
  expect(frame.indices).toEqual([3, 2]);
  expect(frame.input.rows).toEqual([
    { name: "f", self: 9, inclusive: 9 },
    { name: "f", self: 2, inclusive: 7 },
  ]);
  expect(frame.height).toBe(44);
});

test("formats UTC, milliseconds and trace labels without exposing full IDs", () => {
  const trace = "1234567890abcdef1234567890abcdef";
  const result = data("ts:timestamp body severity trace_id", [
    ["1001999999", "timeout", "warn", trace],
    ["1002000000", "timeout", "warn", "0".repeat(32)],
  ]);
  const frame = draw("logs", result, 600);
  expect(JSON.stringify(frame.input)).not.toContain(trace);
  const labels = frame.picture.shapes.flatMap((s) => (s.type === "text" ? [s.text] : []));
  expect(labels).toContain("00:00:01.001");
  expect(labels.filter((s) => s.startsWith("Trace"))).toEqual(["Trace …abcdef"]);
  const chart = draw(
    "line",
    data("ts:timestamp ms:float", [
      [0, 100],
      [60e9, 200],
    ]),
    500,
    0,
    216,
  );
  expect(chart.picture.shapes).toContainEqual(expect.objectContaining({ text: "00:01" }));
  expect(chart.picture.shapes).toContainEqual(expect.objectContaining({ text: "200 ms" }));
  const requests = data("ts:timestamp duration:duration name service status", [
    [0, "200000000", "charge", "checkout", "error"],
    [240e6, 100e6, "charge retry", "checkout", "ok"],
  ]);
  const waterfall = draw("waterfall", requests, 700);
  expect(waterfall.picture.shapes).toContainEqual(
    expect.objectContaining({ text: "ERROR · checkout · charge  200 ms", fill: "red" }),
  );
  expect(waterfall.picture.shapes).toContainEqual(
    expect.objectContaining({ text: "checkout · charge retry  100 ms", fill: "green" }),
  );
});

test("only explicitly approved package bytes run, under their exact ID and digest", async () => {
  const bytes = JSON.stringify(latencyBudget);
  const hash = (s: string) => `sha256:${createHash("sha256").update(s).digest("hex")}`;
  const view = { mark: latencyBudget.id, digest: hash(bytes), above: 250 };
  expect(() => prepare(view, series, 300, 0, 90)).toThrow(/not approved/u);
  await expect(approve(`${bytes} `, view.digest)).rejects.toThrow(/mismatch/u);
  const incompatible = JSON.stringify({ ...latencyBudget, api: 2 });
  await expect(approve(incompatible, hash(incompatible))).rejects.toThrow(/API/u);
  const modified = JSON.stringify({ ...latencyBudget, source: latencyBudget.source + "\n" });
  await expect(approve(modified, hash(modified))).rejects.toThrow(/vetted/u);
  await approve(bytes, view.digest);
  expect(draw(view, series).picture.caption).toBe("1 over 250 ms");
  for (const changes of [
    { above: -1 },
    { source: "other" },
    { mark: "team/another@1" },
    { digest: hash(`${bytes} `) },
  ]) {
    expect(() => prepare({ ...view, ...changes }, series, 300, 0, 90)).toThrow();
  }
});
