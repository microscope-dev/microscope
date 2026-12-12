import { expect, test } from "vitest";

import type { Rows } from "../src/dashboards/model";
import { approve, latencyBudget, prepare } from "../src/dashboards/packages";
import { validate } from "../src/visualize/picture";
import { context, framed } from "./sandboxes";

test("switches from a bundled line to the approved budget package in the same sandbox card", async () => {
  const sandbox = framed();
  const bytes = JSON.stringify(latencyBudget);
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(bytes));
  const digest = `sha256:${Array.from(new Uint8Array(hash), (v) => v.toString(16).padStart(2, "0")).join("")}`;
  await approve(bytes, digest);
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
  for (const view of ["line", { mark: latencyBudget.id, digest }]) {
    const { code, input, indices } = prepare(view, result, context.width, 0, 216);
    const outcome = await sandbox.draw("latency", code, input, context);
    if (outcome.kind !== "picture") throw new Error(JSON.stringify(outcome));
    const picture = validate(outcome.picture, indices.length);
    expect(picture.bands?.[0]?.spans.map((s) => s[2])).toEqual([0, 2]);
    if (view !== "line") expect(picture.caption).toBe("1 over 200 ms");
  }
});
