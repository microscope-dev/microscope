import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import {
  close,
  dock,
  group,
  type Layout,
  MIN_SIZE,
  nodeAt,
  nudge,
  open,
  panesOf,
  parseLayout,
  type Path,
  rectsOf,
  resize,
  split,
  validate,
  type Zone,
} from "../src/dock/layout";

const PANES = ["a", "b", "c", "d", "e", "f", "g"] as const;
const ZONES: readonly Zone[] = ["left", "right", "top", "bottom", "center"];

type Op =
  | { op: "open"; pane: string; near: string }
  | { op: "close"; pane: string }
  | { op: "dock"; pane: string; target: string; zone: Zone }
  | { op: "nudge"; pane: string; heading: "left" | "right" | "up" | "down" }
  | { op: "resize"; pick: number; handle: number; delta: number };

const pane = fc.constantFrom(...PANES);

/** Where each run starts: one tab group, or every pane spread over nested splits. */
const anyStart = fc.constantFrom<Layout>(
  group(["a"]),
  split("row", [
    group(["a", "b"]),
    split("column", [group(["c"]), split("row", [group(["d"]), group(["e", "f"])])], [0.3, 0.7]),
    group(["g"]),
  ]),
);
const anyOp: fc.Arbitrary<Op> = fc.oneof(
  fc.record({ op: fc.constant("open" as const), pane, near: pane }),
  fc.record({ op: fc.constant("close" as const), pane }),
  fc.record({
    op: fc.constant("dock" as const),
    pane,
    target: pane,
    zone: fc.constantFrom(...ZONES),
  }),
  fc.record({
    op: fc.constant("nudge" as const),
    pane,
    heading: fc.constantFrom("left" as const, "right" as const, "up" as const, "down" as const),
  }),
  fc.record({
    op: fc.constant("resize" as const),
    pick: fc.nat(),
    handle: fc.nat({ max: 6 }),
    delta: fc.double({ min: -2, max: 2, noNaN: true }),
  }),
);

const sizesAt = (layout: Layout, path: Path): readonly number[] => {
  const node = nodeAt(layout, path);
  return node?.kind === "split" ? node.sizes : [];
};

function splitPaths(layout: Layout): Path[] {
  const out: Path[] = [];
  const walk = (path: Path) => {
    const node = nodeAt(layout, path);
    if (node?.kind === "split") {
      out.push(path);
      node.children.forEach((_, at) => walk([...path, at]));
    }
  };
  walk([]);
  return out;
}

/** Applies an op to both the layout and a plain set of open panes, the model it must match. */
function apply(layout: Layout, open_: Set<string>, step: Op): Layout {
  switch (step.op) {
    case "open":
      open_.add(step.pane);
      return open(layout, step.pane, step.near);
    case "close":
      open_.delete(step.pane);
      return close(layout, step.pane);
    case "dock": {
      const next = dock(layout, step.pane, step.target, step.zone);
      if (open_.has(step.target)) {
        open_.add(step.pane);
      }
      return next;
    }
    case "nudge":
      return nudge(layout, step.pane, step.heading);
    case "resize": {
      const paths = splitPaths(layout);
      const path = paths[step.pick % Math.max(1, paths.length)];
      const node = path ? nodeAt(layout, path) : null;
      // Pick a real boundary, so every resize op exercises the clamp.
      const handles = node?.kind === "split" ? node.children.length - 1 : 1;
      return path ? resize(layout, path, step.handle % handles, step.delta) : layout;
    }
  }
}

describe("dock layout", () => {
  test("random split, move, resize, and close sequences keep the tree valid", () => {
    fc.assert(
      fc.property(anyStart, fc.array(anyOp, { maxLength: 60 }), (start, ops) => {
        let layout: Layout = start;
        const model = new Set(panesOf(start));
        for (const step of ops) {
          const before = layout;
          layout = apply(layout, model, step);
          expect(validate(layout), JSON.stringify({ step, before })).toEqual([]);
          const listed = panesOf(layout);
          // No orphans and no duplicates: exactly the panes the model says are open.
          expect(new Set(listed).size).toBe(listed.length);
          expect(new Set(listed)).toEqual(model);
          if (step.op === "resize") {
            // A resize never shrinks a neighbor below the minimum it started above.
            const sizesBefore = splitPaths(before).flatMap((path) => sizesAt(before, path));
            const smallest = Math.min(MIN_SIZE, ...sizesBefore);
            for (const path of splitPaths(layout)) {
              for (const size of sizesAt(layout, path)) {
                expect(size).toBeGreaterThanOrEqual(smallest - 1e-9);
              }
            }
          }
          // Groups tile the unit square with no gaps or overlaps.
          const area = rectsOf(layout).reduce((sum, each) => sum + each.rect.w * each.rect.h, 0);
          expect(area).toBeCloseTo(layout ? 1 : 0, 9);
        }
      }),
    );
  });

  test("stored layouts round-trip, and any stored JSON parses to a valid layout or null", () => {
    const known = new Set<string>(PANES);
    fc.assert(
      fc.property(anyStart, fc.array(anyOp, { maxLength: 30 }), (start, ops) => {
        let layout: Layout = start;
        const model = new Set(panesOf(start));
        for (const step of ops) {
          layout = apply(layout, model, step);
        }
        expect(parseLayout(JSON.parse(JSON.stringify(layout)), known)).toEqual(layout);
      }),
    );
    const node = fc.letrec((tie) => ({
      node: fc.oneof(
        { depthSize: "small" },
        fc.record({
          kind: fc.constantFrom("group", "split", "other"),
          panes: fc.array(fc.oneof(pane, fc.string(), fc.integer())),
          active: fc.oneof(pane, fc.integer()),
        }),
        fc.record({
          kind: fc.constant("split"),
          dir: fc.constantFrom("row", "column", "diagonal"),
          children: fc.array(tie("node"), { maxLength: 4 }),
          sizes: fc.array(fc.oneof(fc.double(), fc.constant(0.5), fc.string()), { maxLength: 4 }),
        }),
        fc.jsonValue(),
      ),
    }));
    fc.assert(
      fc.property(node.node, (raw) => {
        const parsed = parseLayout(raw, known);
        expect(validate(parsed)).toEqual([]);
        for (const each of panesOf(parsed)) {
          expect(known.has(each)).toBe(true);
        }
      }),
    );
  });

  test("edge drops split on the right side, center drops add a tab", () => {
    const base = group(["a", "b"]);
    expect(dock(base, "c", "a", "left")).toEqual(split("row", [group(["c"]), group(["a", "b"])]));
    expect(dock(base, "c", "b", "bottom")).toEqual(
      split("column", [group(["a", "b"]), group(["c"])]),
    );
    expect(dock(base, "c", "a", "center")).toEqual(group(["a", "b", "c"], "c"));
    // Splitting a pane out of its own group.
    expect(dock(base, "b", "b", "right")).toEqual(split("row", [group(["a"]), group(["b"])]));
    // Dropping the only pane of a group on itself changes nothing.
    const two = split("row", [group(["a"]), group(["b"])]);
    expect(dock(two, "a", "a", "left")).toBe(two);
  });

  test("a drop in the parent's direction becomes a sibling and halves only the target", () => {
    const row = split("row", [group(["a"]), group(["b"])], [0.6, 0.4]);
    const next = dock(row, "c", "a", "right");
    expect(next).toEqual(split("row", [group(["a"]), group(["c"]), group(["b"])], [0.3, 0.3, 0.4]));
  });

  test("closing a pane collapses its split and gives the space back", () => {
    const layout = split("row", [
      group(["a"]),
      split("column", [group(["b"]), group(["c"])], [0.25, 0.75]),
    ]);
    expect(close(layout, "b")).toEqual(split("row", [group(["a"]), group(["c"])]));
    expect(close(close(layout, "b"), "c")).toEqual(group(["a"]));
    expect(close(group(["a"]), "a")).toBeNull();
    // Closing the active tab activates its neighbor.
    expect(close(group(["a", "b", "c"], "b"), "b")).toEqual(group(["a", "c"], "c"));
  });

  test("resize clamps each neighbor to the minimum", () => {
    const row = split("row", [group(["a"]), group(["b"]), group(["c"])], [0.2, 0.3, 0.5]);
    const next = resize(row, [], 0, 0.1);
    const sizes = next?.kind === "split" ? next.sizes : [];
    expect(sizes.map((size) => size.toFixed(9))).toEqual([
      "0.300000000",
      "0.200000000",
      "0.500000000",
    ]);
    const squeezed = resize(row, [], 0, -1);
    expect(squeezed?.kind === "split" && squeezed.sizes[0]).toBeCloseTo(MIN_SIZE);
    const pinned = resize(row, [], 1, 5);
    expect(pinned?.kind === "split" && pinned.sizes[1]).toBeCloseTo(0.75);
    expect(pinned?.kind === "split" && pinned.sizes[2]).toBeCloseTo(MIN_SIZE);
  });

  test("nudge moves into the neighbor that way, or splits out at the edge", () => {
    const layout = split("row", [group(["a", "b"]), split("column", [group(["c"]), group(["d"])])]);
    expect(panesOf(nudge(layout, "b", "right"))).toEqual(["a", "c", "b", "d"]);
    // From d, up is c.
    expect(nudge(layout, "d", "up")).toEqual(
      split("row", [group(["a", "b"]), group(["c", "d"], "d")]),
    );
    expect(nudge(layout, "a", "left")).toEqual(
      split(
        "row",
        [group(["a"]), group(["b"]), split("column", [group(["c"]), group(["d"])])],
        [0.25, 0.25, 0.5],
      ),
    );
  });
});
test("docking at a tab slot preserves order in the same group and across groups", () => {
  const base = group(["a", "b", "c"]);
  const moved = dock(base, "c", "a", "center", "a");
  expect(panesOf(moved)).toEqual(["c", "a", "b"]);
  expect(panesOf(dock(moved, "c", "b", "center", "b"))).toEqual(["a", "c", "b"]);
  const across = dock(split("row", [base, group(["d"])]), "d", "c", "center", "b");
  expect(across).toEqual(group(["a", "d", "b", "c"], "d"));
  expect(validate(across)).toEqual([]);
});
