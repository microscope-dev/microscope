import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { frameAt, fromStacks, lineage, pathOf, search, type Stack } from "../src/charts/flame/data";

const name = fc.oneof(
  { weight: 6, arbitrary: fc.constantFrom("main", "run", "parse", "alloc", "hash", "io") },
  { weight: 1, arbitrary: fc.string({ maxLength: 6 }) },
  { weight: 1, arbitrary: fc.constantFrom("a;b", "50%", "%3B", "") },
);

const anyStacks = fc.array(
  fc.record({
    frames: fc.array(name, { maxLength: 8 }),
    weight: fc.integer({ min: 0, max: 1000 }),
    base: fc.option(fc.integer({ min: 0, max: 1000 }), { nil: undefined }),
  }),
  { maxLength: 60 },
);

describe("flamegraph data", () => {
  test("frames nest: children tile inside their parent, and totals add up", () => {
    fc.assert(
      fc.property(anyStacks, (stacks) => {
        const data = fromStacks(stacks as Stack[]);
        const all = stacks.reduce((sum, each) => sum + each.weight, 0);
        expect(data.total[0]).toBe(all);
        let selfSum = 0;
        for (let frame = 0; frame < data.count; frame += 1) {
          selfSum += data.self[frame] ?? 0;
          const parent = data.parent[frame] ?? -1;
          if (frame === 0) {
            expect(parent).toBe(-1);
            continue;
          }
          // Preorder: a parent always comes first.
          expect(parent).toBeLessThan(frame);
          expect(data.depth[frame]).toBe((data.depth[parent] ?? 0) + 1);
          const start = data.start[frame] ?? 0;
          const end = start + (data.total[frame] ?? 0);
          expect(start).toBeGreaterThanOrEqual(data.start[parent] ?? 0);
          expect(end).toBeLessThanOrEqual((data.start[parent] ?? 0) + (data.total[parent] ?? 0));
        }
        expect(selfSum).toBe(all);
        // Each frame's total is its self plus its children's totals.
        const childSum = new Float64Array(data.count);
        for (let frame = 1; frame < data.count; frame += 1) {
          const parent = data.parent[frame] ?? 0;
          childSum[parent] = (childSum[parent] ?? 0) + (data.total[frame] ?? 0);
        }
        for (let frame = 0; frame < data.count; frame += 1) {
          expect((data.self[frame] ?? 0) + (childSum[frame] ?? 0)).toBe(data.total[frame]);
        }
        // Levels list every frame once, sorted by start.
        expect(data.levels.reduce((sum, level) => sum + level.length, 0)).toBe(data.count);
        for (const level of data.levels) {
          for (let at = 1; at < level.length; at += 1) {
            expect(data.start[level[at] ?? 0]).toBeGreaterThanOrEqual(
              data.start[level[at - 1] ?? 0] ?? 0,
            );
          }
        }
      }),
    );
  });

  test("a frame's path finds the same frame, whatever its name contains", () => {
    fc.assert(
      fc.property(anyStacks, (stacks) => {
        const data = fromStacks(stacks as Stack[]);
        for (let frame = 0; frame < data.count; frame += 1) {
          // Zero-width frames share a start with a sibling, but their path is still exact.
          expect(frameAt(data, pathOf(data, frame))).toBe(frame);
        }
      }),
    );
  });

  test("paths are readable and missing stacks are -1", () => {
    const data = fromStacks([
      { frames: ["main", "a;b", "50%"], weight: 3 },
      { frames: ["main", "other"], weight: 1 },
    ]);
    const leaf = frameAt(data, "main;a%3Bb;50%25");
    expect(leaf).toBeGreaterThan(0);
    expect(lineage(data, leaf).map((frame) => data.names[data.name[frame] ?? 0])).toEqual([
      "all",
      "main",
      "a;b",
      "50%",
    ]);
    expect(frameAt(data, "main;gone")).toBe(-1);
    expect(frameAt(data, "main;%E0%A4%A")).toBe(-1);
  });

  test("search counts each matching sample once, even when matches nest", () => {
    const data = fromStacks([
      { frames: ["main", "parse", "parse_inner"], weight: 5 },
      { frames: ["main", "hash"], weight: 3 },
      { frames: ["parse_top"], weight: 2 },
    ]);
    const found = search(data, "PARSE");
    expect(found.samples).toBe(7);
    expect([...found.hits].filter(Boolean)).toHaveLength(3);
    expect(search(data, "  ").samples).toBe(0);
  });
});
