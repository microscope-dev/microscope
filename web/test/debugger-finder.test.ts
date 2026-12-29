import { expect, test } from "vitest";

import { fileTree, findFiles, inventory, titleOf, treeRows } from "../src/debugger/source/finder";
import { parseLoadedSources } from "../src/debugger/sources";

const main = "/project/crates/core/main.rs";
const worker = "/project/crates/core/search.rs";
const lib = "/project/crates/matcher/src/lib.rs";
const runtime = "/compiler/rust/src/lib.rs";
const files = inventory(
  parseLoadedSources({
    sources: [
      { path: main },
      { path: worker },
      { path: runtime, presentationHint: "deemphasize", origin: "runtime" },
      { path: "<generated>" },
    ],
  }),
  [
    lib,
    "/project/crates/printer/src/lib.rs",
    worker,
    "/project/crates/searcher/src/searcher/core.rs",
  ],
);

test("fuzzy files rank by filename and path, with independent line jumps and runtime scope", () => {
  const find = (q: string, all = false) => findFiles(files, q, main, [worker], all);
  expect(find("main.rs:126")[0]).toMatchObject({ path: main, line: 126 });
  expect(find(":194")).toEqual([{ path: main, line: 194 }]);
  expect(find("")[0]?.path).toBe(worker);
  expect(find("core/sea")[0]?.path).toBe(worker);
  expect(find("srchrs")[0]?.path).toBe(worker);
  expect(find("matcher/lib")[0]?.path).toBe(lib);
  expect(find("lib.rs")).toHaveLength(2);
  expect(find("lib.rs", true)).toHaveLength(3);
  expect(find("nothing-like-this")).toHaveLength(0);
  expect(find("<generated>", true)).toHaveLength(0);
  expect(
    titleOf(
      lib,
      files.map((f) => f.path),
    ),
  ).toBe("lib.rs (matcher/src)");
});

test("tree folds runtime, compacts paths and remembers explicit folder choices", () => {
  const tree = fileTree(files);
  const rows = treeRows(tree, new Map(), "/Project/core/main.rs", "");
  expect(rows.filter((r) => r.path).map((r) => r.path)).toEqual([main, worker]);
  expect(rows.find((r) => r.name === "Runtime")?.open).toBe(false);
  expect(rows.some((r) => r.name === "matcher/src")).toBe(true);
  expect(
    treeRows(tree, new Map([["/Project/core", false]]), "/Project/core/main.rs", "").some(
      (r) => r.path === main,
    ),
  ).toBe(false);
});
