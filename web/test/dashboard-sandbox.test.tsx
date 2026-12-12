import { expect, test } from "vitest";

import type { Rows } from "../src/dashboards/model";
import { prepare, refresh } from "../src/dashboards/packages";
import budget from "../src/dashboards/packages/latency-budget.js?raw";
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
