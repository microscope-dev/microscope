import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { group, type Layout, split, validate } from "../src/dock/layout";
import { layoutParam } from "../src/dock/param";
import { callersOf, calleesOf, functionsOf, invertTree } from "../src/fleet/tree";
import type { CallTree } from "../src/profiler/model";

const NAMES = ["main", "serve", "parse", "utf8", "alloc"] as const;

interface Stack {
  path: number[];
  own: number;
  baseOwn: number;
}

/**
 * A call tree in preorder, built the slow, obvious way: every prefix of every stack is a node,
 * and paths sorted with prefixes first are a preorder.
 */
function treeOf(stacks: readonly Stack[], compared = false): CallTree {
  const nodes = new Map<string, { path: number[]; own: number; baseOwn: number }>();
  for (const stack of stacks) {
    for (let length = 1; length <= stack.path.length; length += 1) {
      const path = stack.path.slice(0, length);
      const id = path.join(",");
      const node = nodes.get(id) ?? { path, own: 0, baseOwn: 0 };
      if (length === stack.path.length) {
        node.own += stack.own;
        node.baseOwn += stack.baseOwn;
      }
      nodes.set(id, node);
    }
  }
  const order = [...nodes.values()].toSorted((a, b) => {
    for (let at = 0; at < Math.min(a.path.length, b.path.length); at += 1) {
      const diff = (a.path[at] ?? 0) - (b.path[at] ?? 0);
      if (diff !== 0) {
        return diff;
      }
    }
    return a.path.length - b.path.length;
  });
  const under = (prefix: number[], field: "own" | "baseOwn") =>
    order
      .filter((each) => prefix.every((key, at) => each.path[at] === key))
      .reduce((sum, each) => sum + each[field], 0);
  return {
    count: order.length,
    own: Float64Array.from(order, (each) => each.own),
    total: Float64Array.from(order, (each) => under(each.path, "own")),
    key: Uint32Array.from(order, (each) => each.path.at(-1) ?? 0),
    depth: Uint32Array.from(order, (each) => each.path.length - 1),
    keys: NAMES.map((name) => ({ name, kind: "function", module: null, file: null, line: null })),
    weight: stacks.reduce((sum, each) => sum + each.own, 0),
    baseOwn: compared ? Float64Array.from(order, (each) => each.baseOwn) : null,
    baseTotal: compared ? Float64Array.from(order, (each) => under(each.path, "baseOwn")) : null,
    baseWeight: compared ? stacks.reduce((sum, each) => sum + each.baseOwn, 0) : null,
  };
}

const stacks = fc.array(
  fc.record({
    path: fc.array(fc.integer({ min: 0, max: NAMES.length - 1 }), { minLength: 1, maxLength: 6 }),
    own: fc.integer({ min: 0, max: 50 }),
    baseOwn: fc.integer({ min: 0, max: 50 }),
  }),
  { maxLength: 25 },
);

/** Each stack once, root first, as "a;b;c" with its weight; zero weights left out. */
function stacksOf(tree: CallTree, field: "own" | "baseOwn" = "own"): Map<string, number> {
  const out = new Map<string, number>();
  const path: string[] = [];
  for (let node = 0; node < tree.count; node += 1) {
    path.length = tree.depth[node] ?? 0;
    path.push(tree.keys[tree.key[node] ?? 0]?.name ?? "?");
    const weight = (field === "own" ? tree.own : tree.baseOwn)?.[node] ?? 0;
    if (weight > 0) {
      const id = path.join(";");
      out.set(id, (out.get(id) ?? 0) + weight);
    }
  }
  return out;
}

/** The function's total by brute force: every stack with it anywhere counts once. */
function totalOf(list: readonly Stack[], key: number, field: "own" | "baseOwn" = "own") {
  return list.filter((each) => each.path.includes(key)).reduce((sum, each) => sum + each[field], 0);
}

describe("fleet call tree views", () => {
  test("Top Functions: self sums to the weight, and recursion counts a stack once", () => {
    fc.assert(
      fc.property(stacks, (list) => {
        const tree = treeOf(list, true);
        const answer = functionsOf(tree);
        expect(answer.rows.reduce((sum, row) => sum + row.own, 0)).toBe(tree.weight);
        for (const row of answer.rows) {
          expect(row.total).toBe(totalOf(list, row.key));
          expect(row.baseTotal).toBe(totalOf(list, row.key, "baseOwn"));
        }
      }),
    );
    // main;parse;parse;utf8 is one stack through parse, not two.
    const answer = functionsOf(treeOf([{ path: [0, 2, 2, 3], own: 7, baseOwn: 0 }]));
    expect(answer.rows.find((row) => row.key === 2)).toMatchObject({ own: 0, total: 7 });
  });

  test("bottom-up holds the same stacks, reversed", () => {
    fc.assert(
      fc.property(stacks, (list) => {
        const tree = treeOf(list, true);
        const inverted = invertTree(tree);
        expect(validTree(inverted)).toBe(true);
        const reversed = (map: Map<string, number>) =>
          new Map([...map].map(([id, weight]) => [id.split(";").toReversed().join(";"), weight]));
        expect(stacksOf(inverted)).toStrictEqual(reversed(stacksOf(tree)));
        expect(stacksOf(inverted, "baseOwn")).toStrictEqual(reversed(stacksOf(tree, "baseOwn")));
        expect(inverted.weight).toBe(tree.weight);
        expect(inverted.baseWeight).toBe(tree.baseWeight);
      }),
    );
  });

  test("callers and callees each hold all of a function's time, under the function", () => {
    fc.assert(
      fc.property(stacks, fc.integer({ min: 0, max: NAMES.length - 1 }), (list, key) => {
        const tree = treeOf(list, true);
        const name = NAMES[key] ?? "";
        for (const view of [callersOf(tree, name), calleesOf(tree, name)]) {
          expect(validTree(view)).toBe(true);
          expect(view.weight).toBe(totalOf(list, key));
          expect(view.baseWeight).toBe(totalOf(list, key, "baseOwn"));
          for (let node = 0; node < view.count; node += 1) {
            if (view.depth[node] === 0) {
              expect(view.keys[view.key[node] ?? 0]?.name).toBe(name);
            }
          }
        }
      }),
    );
    // main;serve;parse;utf8 and main;parse: parse's callers are serve and main, its callee utf8.
    const tree = treeOf([
      { path: [0, 1, 2, 3], own: 5, baseOwn: 0 },
      { path: [0, 2], own: 3, baseOwn: 0 },
    ]);
    expect(stacksOf(callersOf(tree, "parse"))).toStrictEqual(
      new Map([
        ["parse;serve;main", 5],
        ["parse;main", 3],
      ]),
    );
    expect(stacksOf(calleesOf(tree, "parse"))).toStrictEqual(
      new Map([
        ["parse;utf8", 5],
        ["parse", 3],
      ]),
    );
  });
});

/** Preorder depths never jump more than one level, and totals cover their subtrees. */
function validTree(tree: CallTree): boolean {
  let previous = -1;
  for (let node = 0; node < tree.count; node += 1) {
    const depth = tree.depth[node] ?? 0;
    if (depth > previous + 1) {
      return false;
    }
    previous = depth;
    let below = tree.own[node] ?? 0;
    for (let child = node + 1; child < tree.count && (tree.depth[child] ?? 0) > depth; child += 1) {
      below += tree.own[child] ?? 0;
    }
    if (below !== tree.total[node]) {
      return false;
    }
  }
  return true;
}

describe("dock layout in the URL", () => {
  const CODES = { a: "a", b: "b", c: "c", d: "d", e: "e" };
  const fallback = group(["a"]);
  const codec = layoutParam(CODES, fallback);
  const ids = Object.keys(CODES);

  const layouts: fc.Arbitrary<Layout> = fc
    .tuple(
      fc.shuffledSubarray(ids, { minLength: 1 }),
      fc.array(fc.integer({ min: 1, max: 999 }), { minLength: 5, maxLength: 5 }),
      fc.array(fc.boolean(), { minLength: 5, maxLength: 5 }),
      fc.nat(),
    )
    .map(([panes, sizes, cuts, active]) => {
      // Cut the panes into tab groups, then nest the groups in alternating splits.
      const groups: string[][] = [[]];
      for (const [at, pane] of panes.entries()) {
        if (at > 0 && cuts[at]) {
          groups.push([]);
        }
        groups.at(-1)?.push(pane);
      }
      const nodes = groups.map((each) => group(each, each[active % each.length]));
      const build = (from: number, dir: "row" | "column"): Layout => {
        const rest = nodes.slice(from);
        if (rest.length === 1) {
          return rest[0] ?? null;
        }
        const tail = build(from + 1, dir === "row" ? "column" : "row");
        const head = nodes[from];
        return head && tail ? split(dir, [head, tail], [sizes[from] ?? 1, 1000]) : null;
      };
      return build(0, "row");
    });

  test("a layout survives the URL, tabs and all, with sizes to a thousandth", () => {
    fc.assert(
      fc.property(layouts, (layout) => {
        const raw = codec.format(layout);
        expect(raw).toMatch(/^[\w.*-]+$/u);
        const back = codec.parse(raw);
        expect(back).not.toBeNull();
        expect(validate(back ?? null)).toStrictEqual([]);
        expect(codec.format(back ?? null)).toBe(raw);
        expect(new URLSearchParams({ layout: raw }).toString()).toBe(`layout=${raw}`);
      }),
    );
    expect(codec.format(split("row", [group(["a", "b"], "b"), group(["c"])], [0.25, 0.75]))).toBe(
      "_r250.750-ab*-c",
    );
  });

  test("a damaged or foreign layout is rejected rather than half read", () => {
    for (const raw of [
      "",
      "x",
      "ab*c*",
      "_r500.500-a",
      "_r500.500-a-b-c",
      "_q500.500-a-b",
      "a-b",
    ]) {
      expect(codec.parse(raw), raw).toBeNull();
    }
  });
});
