import { createSignal } from "solid-js";
import { afterEach, expect, test, vi } from "vitest";

import type { Rows } from "../src/dashboards/model";
import { plugin, prepare, refresh } from "../src/dashboards/packages";
import budget from "../src/dashboards/packages/latency-budget.js?raw";
import { createWatcher } from "../src/dashboards/packages/watch";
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

test("repository discovery isolates manifest errors and reloads removed files", async () => {
  const files = [
    { name: "budget", source: budget },
    { name: "bad", source: "// microscope: not JSON" },
  ];
  vi.stubGlobal("fetch", () => Promise.resolve(Response.json(files)));
  const root = render(() => {
    const watcher = createWatcher(
      () => true,
      () => "local",
    );
    return <span>{watcher.error()}</span>;
  });
  await expect.poll(() => plugin(id)?.source).toBe(budget);
  await expect.poll(() => root.textContent).toContain("bad.js");
  files.length = 0;
  await expect.poll(() => plugin(id), { timeout: 3000 }).toBeUndefined();
  expect(root.textContent).not.toContain("bad.js");
});

test("switching accounts clears the registry and ignores a pending folder choice", async () => {
  vi.stubGlobal("showDirectoryPicker", () =>
    Promise.resolve({ name: "previous", values: () => [] }),
  );
  const [account, change] = createSignal("one");
  let watcher!: ReturnType<typeof createWatcher>;
  render(() => {
    watcher = createWatcher(() => false, account);
    return null;
  });
  act(() => watcher.loadFiles([new File([budget], "budget.js")]));
  await expect.poll(() => plugin(id)?.source).toBe(budget);
  const choosing = watcher.selectDirectory?.();
  act(() => change("two"));
  await choosing;
  expect(watcher.source()).toBeNull();
  expect(plugin(id)).toBeUndefined();
});

test("hosted directories watch JS files until stopped", async () => {
  let source = budget;
  vi.stubGlobal("showDirectoryPicker", () => ({
    name: "views",
    values: () => [
      { kind: "file", name: "budget.js", getFile: () => new File([source], "budget.js") },
    ],
  }));
  let watcher!: ReturnType<typeof createWatcher>;
  render(() => {
    watcher = createWatcher(
      () => false,
      () => "user",
    );
    return null;
  });
  await watcher.selectDirectory?.();
  await expect.poll(() => plugin(id)?.source).toBe(budget);
  source = `${budget}\n`;
  await expect.poll(() => plugin(id)?.source, { timeout: 3000 }).toBe(source);
  act(watcher.stop);
  await expect.poll(() => plugin(id)).toBeUndefined();
});
