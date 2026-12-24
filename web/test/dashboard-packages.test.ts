import { runInNewContext } from "node:vm";

import { expect, test } from "vitest";

import {
  panelHeight,
  type Result,
  type Rows,
  type Tree,
  type View,
  withPanelHeight,
} from "../src/dashboards/model";
import { marks, parsePlugin, prepare } from "../src/dashboards/packages";
import { fit } from "../src/dashboards/packages/project";
import { validate } from "../src/visualize/visualization";

function data(schema: string, rows: Rows["rows"]): Rows {
  const columns = schema.split(" ").map((key) => {
    const [name = "", type = "string"] = key.split(":");
    return { name, type };
  });
  return { kind: "rows", columns, rows, truncated: false };
}

test("panel height is bounded layout metadata, not a plugin option", () => {
  expect(panelHeight("table")).toBe(216);
  expect(panelHeight({ mark: "table", panelHeight: "300" })).toBe(216);
  expect(panelHeight({ mark: "table", panelHeight: 1500 })).toBe(1200);
  const small = withPanelHeight("table", 10);
  expect(small).toEqual({ mark: "table", panelHeight: 120 });
  expect(withPanelHeight(small, 216)).toBe("table");
  expect(prepare(small, data("name", [["a"]]), 300, 0, 120).input.options).toEqual({});

  const view = { mark: "team/chart@1", fields: { value: "n" }, digest: "abc", color: "blue" };
  const taller = withPanelHeight(view, 319.8);
  expect(taller).toEqual({ ...view, panelHeight: 320 });
  expect(withPanelHeight(taller, 216)).toEqual(view);
  expect(panelHeight(taller)).toBe(320);
});

test("table plugins receive typed cells in column order for the visible window", () => {
  const result = data("a b c d", [
    [0, true, "one", []],
    [false, null, 2, ["x", "y"]],
  ]);
  const { input } = prepare("table", result, 300, 48, 24);
  expect(input.rows).toEqual([{ cells: [false, null, 2, ["x", "y"]] }]);
});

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

const utc = { zone: () => "UTC", wall: (ns: bigint) => ns };

// Execute only the scripts shipped with the test build. Clone across realms like postMessage.
function draw(
  view: View,
  result: Result,
  width = 300,
  offset = 0,
  height = 90,
  { zone, wall } = utc,
) {
  const frame = prepare(view, result, width, offset, height);
  let visualization: unknown;
  const theme = {
    ink: "black",
    bad: "red",
    good: "green",
    accent: "blue",
    series: ["orange"],
    heat: ["white", "gray", "black"],
  };
  runInNewContext(frame.code.source, {
    microscope: {
      theme,
      zone,
      wall,
      draw(fn: (input: unknown, context: { width: number }) => unknown) {
        visualization = fn(frame.input, { width });
      },
    },
  });
  expect(frame.indices.length).toBe(frame.input.rows.length);
  return {
    ...frame,
    visualization: validate(structuredClone(visualization), frame.indices.length),
  };
}

test("every package emits a validated, selectable visualization", () => {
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
  expect(Object.keys(fixtures).toSorted()).toEqual(marks().toSorted());
  for (const [mark, result] of Object.entries(fixtures)) {
    const { visualization, code } = draw(mark, result);
    expect(parsePlugin(code.source).projection).toBe(mark);
    expect(visualization.bands?.length, mark).toBeGreaterThan(0);
    expect(visualization.caption, mark).toBeTruthy();
  }
});

test("heatmap colors run from the first of the ramp to the last", () => {
  const bins = data("t:timestamp bucket:int count:int", [
    [1, 5, 0],
    [2, 5, 99],
  ]);
  const { visualization } = draw("heatmap", bins);
  expect(visualization.shapes.map((shape) => shape.fill)).toEqual(["white", "black"]);
});

test.each(["ranked", "breakdown", "timeline", "waterfall"])(
  "%s only reads the snapshot once per mapping",
  (mark) => {
    let reads = 0;
    const result = data(
      "t:timestamp duration:duration label value:int other:int",
      Array.from({ length: 100 }, (_, i) => [i, 10, `row ${i}`, i, 100 - i]),
    );
    Object.defineProperty(result.rows[0], 2, {
      get() {
        reads++;
        return "first";
      },
    });
    const ranked = mark === "ranked" || mark === "breakdown";
    const view = ranked ? { mark, fields: { value: "value" } } : mark;
    prepare(view, result, 300, 0, 24);
    const next = prepare(view, result, 500, 24, 24);
    expect(next.indices).toEqual([ranked ? 98 : 1]);
    expect(reads).toBe(1);
    if (ranked)
      expect(prepare({ mark, fields: { value: "other" } }, result, 300, 0, 24).indices).toEqual([
        0,
      ]);
    prepare(view, { ...result }, 300, 0, 24);
    expect(reads).toBe(ranked ? 3 : 2);
  },
);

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
  expect(draw("stat", data("n:int", [[null]])).visualization.caption).toBe("No value");
});

test("scroll windows include partial rows and clip hit tests", () => {
  for (const mark of ["table", "logs"]) {
    const header = mark === "table" ? 24 : 0;
    const frame = draw(mark, logs, 200, 2404 + header, 48);
    expect(frame.indices).toEqual([100, 101, 102]);
    expect(frame.height).toBe(24000 + header);
    expect(frame.visualization.bands?.map((b) => [b.top, b.end])).toEqual([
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
  const { visualization } = draw("line", series);
  expect(visualization.shapes.some((s) => s.type === "line")).toBe(false);
  expect(visualization.bands?.[0]?.spans).toEqual([
    [0, 100, 0],
    [200, 300, 2],
  ]);
});

test("latency uses real bucket positions, leaves gaps and counts only strict breaches", () => {
  const input = data("ts:timestamp p95_ms:float", [
    [15, 201],
    [10, 200],
    [11, null],
    [12, 0],
  ]);
  const { visualization, indices } = draw("latency", input, 600, 0, 216);
  expect(indices).toEqual([1, 2, 3, 0]);
  expect(visualization.caption).toBe("1 over 200 ms");
  expect(visualization.timeAxis).toEqual({ fromNs: "10", toNs: "16" });
  expect(visualization.bands?.[0]?.spans).toEqual([
    [0, 100, 0],
    [200, 300, 2],
    [500, 600, 3],
  ]);
  expect(visualization.shapes.filter((s) => s.fill === "red")).toHaveLength(1);
});

test("a latency column that is not in ms is reported before drawing", () => {
  const problem = (name: string) =>
    fit("latency", {}, data(`t:timestamp ${name}:float`, []).columns)[1]?.problem;
  expect(problem("value")).toBe("ms");
  expect(problem("p95_ms")).toBeUndefined();
  expect(() =>
    prepare("latency", data("t:timestamp value:float", [["1", 2]]), 400, 0, 200),
  ).toThrow("latency: value must be in ms");
});

test("trace duration bars keep the same scale across windows", () => {
  const result = data("ts:timestamp trace_id duration:duration", [
    [0, "a", 100],
    [1, "b", 25],
  ]);
  const frame = draw("traces", result, 500, 24, 24);
  expect(frame.visualization.caption).toContain("max 100 ns");
  expect(frame.visualization.shapes).toContainEqual(
    expect.objectContaining({ width: 22.5, fill: "blue" }),
  );
});

test("waterfalls nest out-of-order children and preserve nanosecond overlap", () => {
  const { indices, visualization } = draw("waterfall", spans, 100);
  expect(indices).toEqual([1, 0, 2]);
  expect(visualization.bands?.[1]?.spans).toEqual([[10, 40, 1]]);
  expect(JSON.stringify(visualization)).toContain("Missing parent");
});

test("zoom and depth slicing preserve host frame indices without exposing keys", () => {
  const frame = draw("flame", profile, 100, 22, 22);
  expect(frame.indices).toEqual([1, 2]);
  expect(frame.visualization.bands?.[0]?.spans).toEqual([
    [0, 30, 0],
    [30, 90, 1],
  ]);
  expect(JSON.stringify(frame.input)).not.toContain("right");
  const zoom = draw({ mark: "flame", focus: "right" }, profile, 100);
  expect(zoom.indices).toEqual([2]);
  expect(zoom.visualization.bands?.[0]?.spans).toEqual([[0, 100, 0]]);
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
  expect(pixels.visualization.shapes[0]?.type).toBe("image");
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

test("charts read time on the chosen zone's clock", () => {
  const kolkata = { zone: () => "IST", wall: (ns: bigint) => ns + 19_800_000_000_000n };
  const texts = (view: View, result: Result) =>
    draw(view, result, 600, 0, 216, kolkata).visualization.shapes.flatMap((shape) =>
      shape.type === "text" ? [shape.text] : [],
    );
  const captions = (view: View, result: Result) =>
    draw(view, result, 600, 0, 216, kolkata).visualization.caption;
  const log = data("ts:timestamp body severity", [["1001999999", "timeout", "warn"]]);
  expect(texts("logs", log)).toContain("05:30:01.001");
  expect(captions("logs", log)).toContain("IST");
  const hours = data("ts:timestamp n:int", [
    [0, 1],
    [6 * 3600e9, 2],
  ]);
  // Ticks stay on whole hours there, not half past.
  const ticks = texts("line", hours).filter((text) => / \d\d:\d\d$/u.test(text));
  expect(ticks.length).toBeGreaterThan(1);
  expect(ticks.every((text) => text.endsWith(":00"))).toBe(true);
  expect(captions("line", hours)).toContain("IST");
});

test("daily ticks stay at midnight when the clocks change", () => {
  const hour = 3_600_000_000_000n;
  const day = 24n * hour;
  // Clocks go back an hour halfway through the third day.
  const wall = (ns: bigint) => ns - (ns < 2n * day + 12n * hour ? 4n : 5n) * hour;
  const week = data(
    "ts:timestamp n:int",
    Array.from({ length: 6 }, (_, i) => [String(4n * hour + BigInt(i) * day), i]),
  );
  const { shapes } = draw("line", week, 700, 0, 216, { zone: () => "EST", wall }).visualization;
  const ticks = shapes.flatMap((shape) =>
    shape.type === "text" && shape.text.startsWith("1970-") ? [shape.text] : [],
  );
  expect(ticks).toEqual([1, 2, 3, 4, 5, 6].map((date) => `1970-01-0${date}`));
});

test("formats UTC, milliseconds and trace labels without exposing full IDs", () => {
  const trace = "1234567890abcdef1234567890abcdef";
  const result = data("ts:timestamp body severity trace_id", [
    ["1001999999", "timeout", "warn", trace],
    ["1002000000", "timeout", "warn", "0".repeat(32)],
  ]);
  const frame = draw("logs", result, 600);
  expect(JSON.stringify(frame.input)).not.toContain(trace);
  const labels = frame.visualization.shapes.flatMap((s) => (s.type === "text" ? [s.text] : []));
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
  expect(chart.visualization.shapes).toContainEqual(expect.objectContaining({ text: "00:01:00" }));
  expect(chart.visualization.shapes).toContainEqual(expect.objectContaining({ text: "200 ms" }));
  const requests = data("ts:timestamp duration:duration name service status", [
    [0, "200000000", "charge", "checkout", "error"],
    [240e6, 100e6, "charge retry", "checkout", "ok"],
  ]);
  const waterfall = draw("waterfall", requests, 700);
  expect(waterfall.visualization.shapes).toEqual(
    expect.arrayContaining([
      expect.objectContaining({ text: "ERROR checkout: charge", fill: "red" }),
      expect.objectContaining({ text: "200 ms" }),
      expect.objectContaining({ text: "checkout: charge retry", fill: "green" }),
      expect.objectContaining({ text: "100 ms" }),
    ]),
  );
});

test("stat retains exact mapped integers and table headers never select data", () => {
  const result = data("n:int requests:u64", [[1, "18446744073709551615"]]);
  const stat = draw({ mark: "stat", fields: { value: "requests" } }, result);
  expect(stat.visualization.caption).toBe("requests: 18446744073709551615");
  expect(draw("table", result).visualization.bands).toEqual([
    { top: 24, end: 48, spans: [[0, 300, 0]] },
  ]);
});

test("ranked includes losses and shares keep the full denominator when scrolled", () => {
  const signed = data("name n:int", [
    ["loss", -2],
    ["gain", 6],
  ]);
  expect(draw("ranked", signed, 400, 24, 24).input).toMatchObject({ minimum: -2, maximum: 6 });
  expect(() => draw("breakdown", signed)).toThrow(/non-negative/u);
  const groups = data("name n:int", [
    ["a", 6],
    ["b", 2],
    ["c", 0],
    ["d", null],
  ]);
  const { visualization } = draw("breakdown", groups, 400, 24, 72);
  expect(visualization.shapes).toEqual(
    expect.arrayContaining(["25%", "0%", "—"].map((text) => expect.objectContaining({ text }))),
  );
});

test("the manifest must be the first line and declare valid options", () => {
  const header = { id: "team/chart@1", projection: "line" };
  expect(() => parsePlugin(`\n// microscope: ${JSON.stringify(header)}`)).toThrow();
  for (const changes of [
    { id: "line" },
    { projection: "constructor" },
    { options: { mark: 1 } },
    { options: { panelHeight: 300 } },
    { options: { bad: 0 } },
    { options: { bad: [] } },
  ])
    expect(() =>
      parsePlugin(`// microscope: ${JSON.stringify({ ...header, ...changes })}`),
    ).toThrow();
});
