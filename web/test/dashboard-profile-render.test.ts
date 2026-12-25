import { runInNewContext } from "node:vm";

import { expect, test } from "vitest";

import type { Tree } from "../src/dashboards/model";
import source from "../src/dashboards/packages/profile.js?raw";
import { treeSlice } from "../src/dashboards/packages/tree";
import { validate } from "../src/visualize/visualization";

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
  const theme = { good: "#115522", bad: "#aa2211" };
  let result: unknown;
  runInNewContext(source, {
    microscope: {
      theme,
      draw(fn: (input: unknown, context: { width: number }) => unknown) {
        result = fn({ ...slice, height: 88, projection: "differential" }, { width: 1200 });
      },
    },
  });
  const viz = validate(structuredClone(result), frames.length);
  const image = viz.shapes[0];
  if (image?.type !== "image" || !("pixels" in image)) throw new Error("Expected dense pixels");
  expect(image.pixels.slice(0, 3)).toEqual(new Uint8ClampedArray([17, 85, 34]));
  expect(image.pixels.slice(4, 7)).toEqual(new Uint8ClampedArray([170, 34, 17]));
  expect(viz.bands?.[0]?.spans.at(-1)).toEqual([1199, 1200, 1199]);
});

test("comparison view gives symbol names width and strips namespaces/arguments before truncating", () => {
  const symbols: Tree = {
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
  const renderAt = (width: number) => {
    const slice = treeSlice("comparison", symbols, width, 0, 88);
    let result: unknown;
    runInNewContext(source, {
      microscope: {
        theme: {
          ink: "#111111",
          ink2: "#555555",
          series: ["#3366cc"],
          heat: ["#eef", "#ccd"],
          good: "#117733",
          bad: "#aa2211",
        },
        draw(fn: (input: unknown, context: { width: number }) => unknown) {
          result = fn({ ...slice, height: 88, projection: "comparison" }, { width });
        },
      },
    });
    const viz = validate(structuredClone(result), slice.rows.length);
    return viz.shapes.flatMap((shape) =>
      shape.type === "text" && shape.anchor === "start" ? [shape.text] : [],
    );
  };
  expect(renderAt(420)).toEqual(["CompileTopLevel", "std::vector::push_back"]);
  expect(renderAt(480)).toEqual(["Compiler::CompileTopLevel", "void std::vector::push_back"]);
});
