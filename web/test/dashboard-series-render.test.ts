import { runInNewContext } from "node:vm";

import { expect, test } from "vitest";

import type { Rows } from "../src/dashboards/model";
import { project, type Projection } from "../src/dashboards/packages/project";
import source from "../src/dashboards/packages/series.js?raw";
import { validate } from "../src/visualize/visualization";

function draw(mark: Projection, names: string[], rows: Rows["rows"], height = 216) {
  const columns = names.map((name) => ({
    name,
    type: name === "t" ? "timestamp" : name === "count" ? "int" : "duration",
  }));
  const width = 400;
  const input = project(
    mark,
    {},
    { kind: "rows", columns, rows, truncated: false },
    width,
    0,
    height,
  );
  let result: unknown;
  runInNewContext(source, {
    microscope: {
      zone: () => "UTC",
      wall: (ns: bigint) => ns,
      theme: { ink: "black", accent: "blue", changed: "orange" },
      draw(fn: (data: unknown, context: { width: number }) => unknown) {
        result = fn({ ...input, projection: mark, height }, { width });
      },
    },
  });
  return validate(structuredClone(result), input.rows.length);
}

test("missing time buckets and null samples split strokes without moving the cursor", () => {
  const plot = draw(
    "line",
    ["t", "value"],
    [
      [0, 500],
      [1, 2000],
      [4, 1e6],
      [5, null],
      [6, 0],
      [7, 1e9],
    ],
  );
  expect(plot.shapes.filter((shape) => shape.type === "polyline")).toHaveLength(2);
  expect(plot.timeAxis).toEqual({ fromNs: "0", toNs: "8" });
  expect(plot.bands?.[0]?.spans).toEqual([
    [0, 50, 0],
    [50, 100, 1],
    [200, 250, 2],
    [300, 350, 4],
    [350, 400, 5],
  ]);
  expect(plot.caption).toContain("Latest 1 s");
});

test("sparse duration buckets leave proportional space on both distribution axes", () => {
  const rows = [
    [0, 10],
    [1e6, null],
    [3e6, 20],
  ];
  const histogram = draw("histogram", ["bucket", "count"], rows);
  expect(histogram.bands?.[0]?.spans).toEqual([
    [0, 100, 0],
    [300, 400, 2],
  ]);
  expect(histogram.caption).toContain("3 ms");
  const heat = draw(
    "heatmap",
    ["t", "bucket", "count"],
    rows.map((row) => [1, row[0] ?? null, row[1] ?? null]),
  );
  const [high, low] = heat.bands ?? [];
  if (!high || !low) throw new Error("missing heatmap bands");
  expect(low.top - high.end).toBeCloseTo(2 * (high.end - high.top));
  expect(high.spans).toEqual([[0, 400, 2]]);
  expect(heat.shapes.some((shape) => shape.type === "text" && shape.text === "Count")).toBe(true);
});

test("dense bars retain both signed extremes per pixel and all keyboard targets", () => {
  const rows = Array.from({ length: 4000 }, (_, i) => [i, i === 1 ? -1e6 : 1e6]);
  const plot = draw("bars", ["t", "value"], rows, 96);
  expect(plot.shapes.length).toBeLessThanOrEqual(802);
  expect(plot.bands?.[0]?.spans).toHaveLength(rows.length);
  const bars = plot.shapes.filter(
    (shape) => shape.type === "rect" && shape.x === 0 && shape.width === 1,
  );
  expect(bars.map((bar) => bar.fill)).toEqual(["blue", "orange"]);
});
