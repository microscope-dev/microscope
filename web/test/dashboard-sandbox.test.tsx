import { afterEach, expect, test } from "vitest";

import type { Rows } from "../src/dashboards/model";
import { prepare, refresh, resolveVisualModule } from "../src/dashboards/packages";
import { clock, setUtc, zoneName } from "../src/time/zone";
import { zonesFor } from "../src/visualize/protocol";
import { context, framed } from "./sandboxes";
import { encodeSimpleAnswer, staticVisualizerWasm } from "./wasm-fixtures";

afterEach(() => {
  refresh([]);
});

test("switches from a bundled line to a custom Wasm visualizer in the same sandbox card", async () => {
  const sandbox = framed();
  const customWasm = staticVisualizerWasm(
    "team/latency-budget",
    encodeSimpleAnswer({
      width: 400,
      height: 216,
      caption: "1 over 200 ms",
      marks: [
        { kind: "rect", x: 0, y: 0, w: 100, h: 20, select: "rows[0]" },
        { kind: "rect", x: 100, y: 0, w: 100, h: 20, select: "rows[2]" },
      ],
    }),
  );
  expect(refresh([{ file: "latency-budget.wasm", wasm: customWasm }])).toEqual([]);
  const result: Rows = {
    kind: "rows",
    truncated: false,
    columns: [
      { name: "t", type: "timestamp" },
      { name: "ms", type: "float" },
    ],
    rows: [
      [0, 400],
      [1, null],
      [2, 30],
    ],
  };
  for (const view of ["line", { mark: "team/latency-budget" }] as const) {
    const {
      plugin: pkg,
      input,
      rowCount,
      paths,
      times,
    } = prepare(view, result, context.width, 0, 216);
    const mod = await resolveVisualModule(pkg);
    const outcome = await sandbox.draw(
      "latency",
      mod,
      input,
      { ...context, paths, zones: zonesFor(times, true) },
      { rowCount },
    );
    if (outcome.kind !== "visualization") throw new Error(JSON.stringify(outcome));
    expect(outcome.visualization.bands?.[0]?.spans.map((s) => s[2])).toEqual([0, 2]);
    if (view !== "line") expect(outcome.visualization.caption).toBe("1 over 200 ms");
  }
});

test.each([true, false])("charts tell the time as the page does, with UTC %s", async (utc) => {
  setUtc(utc);
  for (const at of [Date.UTC(2026, 0, 15, 6, 7), Date.UTC(2026, 6, 15, 6, 7)]) {
    const ns = BigInt(at) * 1_000_000n;
    const {
      plugin: pkg,
      input,
      rowCount,
      times,
    } = prepare(
      "logs",
      {
        kind: "rows",
        truncated: false,
        columns: [
          { name: "ts", type: "timestamp" },
          { name: "severity", type: "string" },
          { name: "body", type: "string" },
        ],
        rows: [[String(ns), "info", "hello"]],
      },
      600,
      0,
      90,
    );
    const mod = await resolveVisualModule(pkg);
    const outcome = await framed().draw(
      "logs",
      mod,
      input,
      { ...context, width: 600, utc, zones: zonesFor(times, utc) },
      { rowCount },
    );
    if (outcome.kind !== "visualization") throw new Error(JSON.stringify(outcome));
    const { caption, shapes } = outcome.visualization;
    expect(caption).toBe(`1 log, ${zoneName(ns)}`);
    expect(shapes).toContainEqual(expect.objectContaining({ text: clock(ns, 12) }));
  }
});
