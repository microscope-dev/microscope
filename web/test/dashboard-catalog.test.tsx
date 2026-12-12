import { afterEach, expect, test, vi } from "vitest";
import { page } from "vitest/browser";

import type { Rows } from "../src/dashboards/model";
import { plugin, prepare, refresh } from "../src/dashboards/packages";
import { Catalog } from "../src/dashboards/packages/Catalog";
import budget from "../src/dashboards/packages/latency-budget.js?raw";
import { act, render } from "./render";

afterEach(() => vi.unstubAllGlobals());
const id = "team/latency-budget@1";

test("custom IDs use their projection, defaults and typed overrides without executing the file", () => {
  const series: Rows = {
    kind: "rows",
    columns: [
      { name: "t", type: "timestamp" },
      { name: "n", type: "int" },
    ],
    rows: [[0, 1]],
    truncated: false,
  };
  const mark = "team/chart@1";
  const options = { above: 200, grid: false, title: "Title" };
  const header = { id: mark, projection: "line", options };
  const source = `// microscope: ${JSON.stringify(header)}\nthrow new Error('not on host')`;
  const file = { name: "chart", source };
  act(() => expect(refresh([file])).toEqual([]));
  const frame = prepare(mark, series, 300, 0, 90);
  expect(frame.code.source).toBe(source);
  expect(frame.input.options).toEqual(options);
  const view = { mark, above: 250, grid: true, title: "" };
  expect(prepare(view, series, 300, 0, 90).input.options).toEqual({
    above: 250,
    grid: true,
    title: "",
  });
  for (const changes of [{ above: -1 }, { title: 1 }, { grid: "false" }, { source: "other" }])
    expect(() => prepare({ ...view, ...changes }, series, 300, 0, 90)).toThrow();
  act(() => refresh([file]));
  expect(prepare(mark, series, 300, 0, 90).code.digest).toBe(frame.code.digest);
  act(() => refresh([{ ...file, source: `${source}\n` }]));
  expect(prepare(mark, series, 300, 0, 90).code.digest).not.toBe(frame.code.digest);
  act(() => expect(refresh([file, file]).join()).toContain("Duplicate"));
  expect(() => prepare(mark, series, 300, 0, 90)).toThrow(/missing/u);
});

test("repository discovery isolates manifest errors and updates a closed catalog", async () => {
  const files = [
    { name: "budget", source: budget },
    { name: "bad", source: "// microscope: not JSON" },
  ];
  vi.stubGlobal("fetch", () => Promise.resolve(Response.json(files)));
  const root = render(() => <Catalog local />);
  await expect.poll(() => plugin(id)?.source).toBe(budget);
  await expect.poll(() => root.textContent).toContain("bad.js");
  files.length = 0;
  await expect.poll(() => plugin(id), { timeout: 3000 }).toBeUndefined();
  expect(root.textContent).not.toContain("bad.js");
});

test("hosted directories watch JS files until stopped", async () => {
  let source = budget;
  vi.stubGlobal("showDirectoryPicker", () => ({
    name: "views",
    values: () => [
      { kind: "file", name: "budget.js", getFile: () => new File([source], "budget.js") },
    ],
  }));
  const root = render(() => <Catalog />);
  root.querySelector("summary")?.click();
  await page.getByRole("button", { name: "Choose visualizer directory" }).click();
  await expect.poll(() => plugin(id)?.source).toBe(budget);
  source = `${budget}\n`;
  await expect.poll(() => plugin(id)?.source, { timeout: 3000 }).toBe(source);
  await page.getByRole("button", { name: "Stop watching" }).click();
  await expect.poll(() => plugin(id)).toBeUndefined();
});
