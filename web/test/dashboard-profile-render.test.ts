import { readFileSync } from "node:fs";
import path from "node:path";

import { expect, test } from "vitest";

import type { Tree } from "../src/dashboards/model";
import { treeSlice } from "../src/dashboards/packages/tree";
import { decodeAnswer, encodeValue, visualizerNames } from "../src/visualize/protocol";
import type { Palette } from "../src/visualize/sandbox";

const WASM_BYTES = readFileSync(path.join(import.meta.dirname, "../generated/visualizers.wasm"));
const WASM_MODULE = new WebAssembly.Module(WASM_BYTES);
const PROFILE_INDEX = visualizerNames(WASM_MODULE).indexOf("profile");

const BASE_PALETTE: Palette = {
  ink: "#111111",
  ink2: "#555555",
  ink3: "#777777",
  paper: "#ffffff",
  surface: "#ffffff",
  line: "#cccccc",
  accent: "#3366cc",
  changed: "#ff8800",
  good: "#117733",
  bad: "#aa2211",
  series: ["#3366cc", "#d97b1c", "#3b8f4e", "#c9a21b", "#8a54c2", "#1c97a0", "#d977a8", "#6a5a3a"],
  heat: ["#eeeeff", "#ccccdd"],
};

function runProfile(input: unknown, width: number, rowCount: number, palette: Palette) {
  const encoded = encodeValue({
    input,
    context: {
      previous: null,
      paths: { rows: "rows" },
      width,
      height: 88,
      theme: "light",
      palette,
      zones: [],
    },
    state: { controls: {}, selected: null },
  });
  const instance = new WebAssembly.Instance(WASM_MODULE, {});
  const exports = instance.exports as {
    memory: WebAssembly.Memory;
    reserve: (n: number) => number;
    draw: (which: number) => bigint;
  };
  const ptr = exports.reserve(encoded.byteLength) >>> 0;
  new Uint8Array(exports.memory.buffer, ptr, encoded.byteLength).set(encoded);
  const packed = BigInt.asUintN(64, exports.draw(PROFILE_INDEX));
  const outPtr = Number(packed >> 32n);
  const outLen = Number(packed & 0xffff_ffffn);
  const answer = decodeAnswer(
    new Uint8Array(exports.memory.buffer, outPtr, outLen).slice(),
    rowCount,
  );
  if (answer.kind === "error") throw new Error(answer.message);
  return answer.visualization;
}

const tree: Tree = {
  kind: "tree",
  unit: "samples",
  truncated: false,
  frames: [
    { key: '["a"]', name: "a", parent: null, depth: 0, self: 2, inclusive: 8, baseline: 7 },
    { key: '["a"]["f"]', name: "f", parent: 0, depth: 1, self: 1, inclusive: 6, baseline: 2 },
    { key: '["a"]["f"]["f"]', name: "f", parent: 1, depth: 2, self: 5, inclusive: 5, baseline: 0 },
    { key: '["f"]', name: "f", parent: null, depth: 0, self: 2, inclusive: 2, baseline: 1 },
    { key: '["b"]', name: "b", parent: null, depth: 0, self: 0, inclusive: 0, baseline: 4 },
  ],
};

test("comparison ranks inclusive changes across callers without counting recursion twice", () => {
  const slice = treeSlice("comparison", tree, 320, 0, 88);
  expect(slice.indices).toEqual([1, 4, 0]);
  expect(slice.rows[0]).toEqual({ name: "f", self: 8, inclusive: 8, baseline: 3 });
  expect(slice.total).toBe(66);
  const scrolled = treeSlice("comparison", tree, 320, 22, 22);
  expect(scrolled.indices).toEqual([4]);
  expect(scrolled).toMatchObject({ peakDelta: 5, profile: { current: 10, baseline: 12 } });
});

test("zoom and scrolling keep root totals, not the visible or differential layout weights", () => {
  for (const mark of ["functions", "tree", "flame", "differential"]) {
    const slice = treeSlice(mark, tree, 200, 22, 22, '["a"]');
    expect(slice.profile).toEqual({ current: 10, baseline: 12 });
  }
});

test("dense differential pixels retain theme colors and selectable one-pixel frames", () => {
  const frames = Array.from({ length: 1200 }, (_, i) => ({
    name: "f",
    key: String(i),
    parent: null,
    depth: 0,
    self: i % 2,
    inclusive: i % 2,
    baseline: 1 - (i % 2),
  }));
  const slice = treeSlice("differential", { ...tree, frames }, 1200, 0, 88);
  const viz = runProfile(
    { ...slice, height: 88, projection: "differential" },
    1200,
    frames.length,
    { ...BASE_PALETTE, good: "#115522", bad: "#aa2211" },
  );
  const image = viz.shapes[0];
  if (image?.type !== "image") throw new Error("Expected dense pixels");
  expect(image.pixels.slice(0, 3)).toEqual(new Uint8Array([17, 85, 34]));
  expect(image.pixels.slice(4, 7)).toEqual(new Uint8Array([170, 34, 17]));
  expect(viz.bands?.[0]?.spans.at(-1)).toEqual([1199, 1200, 1199]);
});

test("comparison view gives symbol names width and strips namespaces/arguments before truncating", () => {
  const cpp: Tree = {
    kind: "tree",
    unit: "nanoseconds",
    truncated: false,
    frames: [
      {
        key: '["a"]',
        name: "v8::internal::Compiler::CompileTopLevel(v8::internal::ScriptOrigin*)",
        parent: null,
        depth: 0,
        self: 2_000_000_000,
        inclusive: 2_500_000_000,
        baseline: 1_000_000_000,
      },
      {
        key: '["b"]',
        name: "void std::vector<v8::internal::Handle<Object>>::push_back(v8::internal::Handle<Object> const&)",
        parent: null,
        depth: 0,
        self: 500_000_000,
        inclusive: 900_000_000,
        baseline: 1_400_000_000,
      },
    ],
  };
  const renderAt = (width: number, symbols = cpp) => {
    const slice = treeSlice("comparison", symbols, width, 0, 88);
    const viz = runProfile(
      { ...slice, height: 88, projection: "comparison" },
      width,
      slice.rows.length,
      BASE_PALETTE,
    );
    return viz.shapes.flatMap((shape) =>
      shape.type === "text" && shape.anchor === "start" ? [shape.text] : [],
    );
  };
  expect(renderAt(420)).toEqual(["CompileTopLevel", "std::vector::push_back"]);
  expect(renderAt(480)).toEqual(["Compiler::CompileTopLevel", "void std::vector::push_back"]);

  const label = (name: string) => {
    const frame = {
      key: '["c"]',
      name,
      parent: null,
      depth: 0,
      self: 1,
      inclusive: 1,
      baseline: 1,
    };
    return renderAt(420, { ...cpp, frames: [frame] });
  };
  expect(
    [
      "<tokio::runtime::time::entry::TimerEntry as core::future::future::Future>::poll",
      "<tokio::runtime::runtime::Runtime>::enter",
      "<alloc::vec::Vec<app::prof::Row>>::extend_desugared::<core::slice::iter::Iter<app::prof::Row>>",
      "app::prof::truth::<alloc::string::String, alloc::string::String>",
      "github.com/user/repo/tpl/texttemplate.(*state).evalCall",
      "github.com/user/repo/list.Map[github.com/user/repo/list.Item]",
      "net/http.(*conn).serve",
    ].map((name) => label(name)),
  ).toEqual([
    ["entry::TimerEntry::poll"],
    ["runtime::Runtime::enter"],
    ["vec::Vec::extend_desugared"],
    ["app::prof::truth"],
    ["(*state).evalCall"],
    ["list.Map"],
    ["net/http.(*conn).serve"],
  ]);
});
