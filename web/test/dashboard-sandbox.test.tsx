import { expect, test } from "vitest";

import type { Rows } from "../src/dashboards/model";
import { prepare, refresh } from "../src/dashboards/packages";
import budget from "../src/dashboards/packages/latency-budget.js?raw";
import { clock, setUtc, zoneName } from "../src/time/zone";
import { validate } from "../src/visualize/visualization";
import { context, framed } from "./sandboxes";

test("switches from a bundled line to a copied budget plugin in the same sandbox card", async () => {
  const sandbox = framed();
  refresh([{ name: "budget", source: budget }]);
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
  for (const view of ["line", { mark: "team/latency-budget@1" }]) {
    const { code, input, indices } = prepare(view, result, context.width, 0, 216);
    const outcome = await sandbox.draw("latency", code, input, context);
    if (outcome.kind !== "visualization") throw new Error(JSON.stringify(outcome));
    const visualization = validate(outcome.visualization, indices.length);
    expect(visualization.bands?.[0]?.spans.map((s) => s[2])).toEqual([0, 2]);
    if (view !== "line") expect(visualization.caption).toBe("1 over 200 ms");
  }
});

test.each([true, false])("charts tell the time as the page does, with UTC %s", async (utc) => {
  setUtc(utc);
  for (const at of [Date.UTC(2026, 0, 15, 6, 7), Date.UTC(2026, 6, 15, 6, 7)]) {
    const ns = BigInt(at) * 1_000_000n;
    const { code, input } = prepare(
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
    const outcome = await framed().draw("logs", code, input, { ...context, width: 600, utc });
    if (outcome.kind !== "visualization") throw new Error(JSON.stringify(outcome));
    const { caption, shapes } = validate(outcome.visualization, 1);
    expect(caption).toBe(`1 log · ${zoneName(ns)}`);
    expect(shapes).toContainEqual(expect.objectContaining({ text: clock(ns, 12) }));
  }
});
