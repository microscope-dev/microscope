import { createSignal } from "solid-js";
import { afterEach, expect, test, vi } from "vitest";

import type { Rows } from "../src/dashboards/model";
import { plugin, prepare, refresh } from "../src/dashboards/packages";
import { createWatcher } from "../src/dashboards/packages/watch";
import { act, render } from "./render";
import { encodeSimpleAnswer, staticVisualizerWasm } from "./wasm-fixtures";

afterEach(() => {
  refresh([]);
  vi.unstubAllGlobals();
});

const id = "team/latency-budget";

function toBase64(bytes: Uint8Array): string {
  let binary = "";
  for (const b of bytes) binary += String.fromCodePoint(b);
  return btoa(binary);
}

const budgetWasm = staticVisualizerWasm(id, encodeSimpleAnswer({ width: 300, height: 90 }));
const budgetWasmV2 = staticVisualizerWasm(
  id,
  encodeSimpleAnswer({ width: 320, height: 90, caption: "v2" }),
);

test("custom Wasm visualizers receive columnar rows directly and deduplicate by name", () => {
  const series: Rows = {
    kind: "rows",
    columns: [
      { name: "t", type: "timestamp" },
      { name: "n", type: "int" },
    ],
    rows: [["1800000000000000000", 1]],
    truncated: false,
  };
  const mark = "team/chart";
  const wasm = staticVisualizerWasm(mark, encodeSimpleAnswer({ width: 300, height: 90 }));
  const wasm2 = staticVisualizerWasm(
    mark,
    encodeSimpleAnswer({ width: 300, height: 90, caption: "updated" }),
  );
  const file = { file: "chart.wasm", wasm };
  act(() => expect(refresh([file])).toEqual([]));
  const frame = prepare(mark, series, 300, 0, 90);
  expect(frame.plugin.kind).toBe("custom");
  expect(frame.rowCount).toBe(1);
  expect(frame.paths).toEqual({ rows: "rows" });
  expect(frame.times).toEqual([1800000000000000000n]);
  const loaded = plugin(mark);
  act(() => refresh([file]));
  expect(plugin(mark)).toBe(loaded);
  act(() => refresh([{ file: "chart.wasm", wasm: wasm2 }]));
  expect(plugin(mark)).not.toBe(loaded);
  act(() => expect(refresh([file, file]).join()).toContain("Duplicate"));
  expect(() => prepare(mark, series, 300, 0, 90)).toThrow(/missing/u);
});

test("repository discovery isolates bad modules and reloads removed files", async () => {
  const files = [
    { file: "budget.wasm", names: [id], digest: "d1", wasm: toBase64(budgetWasm) },
    { file: "bad.wasm", names: ["bad"], digest: "d2", wasm: toBase64(new Uint8Array([1, 2, 3])) },
  ];
  vi.stubGlobal("fetch", () => Promise.resolve(Response.json(files)));
  const root = render(() => {
    const watcher = createWatcher(
      () => true,
      () => "local",
    );
    return <span>{watcher.error()}</span>;
  });
  await expect.poll(() => plugin(id)?.kind).toBe("custom");
  await expect.poll(() => root.textContent).toContain("bad.wasm");
  files.length = 0;
  await expect.poll(() => plugin(id), { timeout: 3000 }).toBeUndefined();
  expect(root.textContent).not.toContain("bad.wasm");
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
  act(() => watcher.loadFiles([new File([budgetWasm as BlobPart], "budget.wasm")]));
  await expect.poll(() => plugin(id)?.kind).toBe("custom");
  const choosing = watcher.selectDirectory?.();
  act(() => change("two"));
  await choosing;
  expect(watcher.source()).toBeNull();
  expect(plugin(id)).toBeUndefined();
});

test("hosted directories watch Wasm files until stopped", async () => {
  let bytes = budgetWasm;
  vi.stubGlobal("showDirectoryPicker", () => ({
    name: "views",
    values: () => [
      {
        kind: "file",
        name: "budget.wasm",
        getFile: () => new File([bytes as BlobPart], "budget.wasm"),
      },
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
  await expect
    .poll(() => {
      const p = plugin(id);
      return p?.kind === "custom" ? p.digest : undefined;
    })
    .toBeDefined();
  const firstDigest = (plugin(id) as { digest?: string } | undefined)?.digest;
  bytes = budgetWasmV2;
  await expect
    .poll(() => (plugin(id) as { digest?: string } | undefined)?.digest, { timeout: 3000 })
    .not.toBe(firstDigest);
  act(watcher.stop);
  await expect.poll(() => plugin(id)).toBeUndefined();
});
