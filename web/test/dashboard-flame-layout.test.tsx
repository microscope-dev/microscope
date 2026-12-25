import { afterEach, expect, test } from "vitest";
import { page } from "vitest/browser";

import type { Tree } from "../src/dashboards/model";
import { Visualization } from "../src/dashboards/Visualization";
import { Sandbox } from "../src/visualize/sandbox";
import { expectAccessible, render } from "./render";

const sandboxes: Sandbox[] = [];
afterEach(() => {
  for (const sandbox of sandboxes.splice(0)) {
    sandbox.dispose();
  }
});

test("flame visualization expands to requested viewport height and shows click hint", async () => {
  const sandbox = new Sandbox("/visualizer-frame");
  sandboxes.push(sandbox);
  const data: Tree = {
    kind: "tree",
    unit: "nanoseconds",
    truncated: false,
    frames: [
      { key: '["main"]', name: "main", parent: null, depth: 0, self: 1e9, inclusive: 2e9 },
      { key: '["main"]["work"]', name: "work", parent: 0, depth: 1, self: 1e9, inclusive: 1e9 },
    ],
  };

  render(() => (
    <div style={{ width: "640px" }}>
      <Visualization
        sandbox={sandbox}
        data={data}
        view="flame"
        viewportHeight={576}
        hint="Click a frame for details"
        select={() => {}}
      />
    </div>
  ));

  await expect.element(page.getByText("Inclusive: 2 s")).toBeVisible();
  await expect.element(page.getByText("Click a frame for details")).toBeVisible();
  const viewport = document.querySelector('[class*="viewport"]') as HTMLElement | null;
  expect(viewport?.getBoundingClientRect().height).toBe(576);
  await expectAccessible();
});
