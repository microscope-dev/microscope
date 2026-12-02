import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { decimate, lowerBound, upperBound } from "../src/charts/decimate";

/** Sorted xs with repeats allowed, and ys that include spikes and NaN gaps. */
const anySeries = fc
  .array(
    fc.record({
      step: fc.oneof(fc.constant(0), fc.double({ min: 0, max: 50, noNaN: true })),
      y: fc.oneof(
        { weight: 8, arbitrary: fc.double({ min: -1e3, max: 1e3, noNaN: true }) },
        { weight: 1, arbitrary: fc.constantFrom(1e9, -1e9) },
        { weight: 1, arbitrary: fc.constant(Number.NaN) },
      ),
    }),
    { minLength: 0, maxLength: 3000 },
  )
  .map((points) => {
    let x = 0;
    const xs: number[] = [];
    const ys: number[] = [];
    for (const point of points) {
      x += point.step;
      xs.push(x);
      ys.push(point.y);
    }
    return { xs, ys };
  });

describe("decimate", () => {
  test("every pixel column keeps its exact min and max, so no spike disappears", () => {
    fc.assert(
      fc.property(
        anySeries,
        fc.integer({ min: 1, max: 400 }),
        fc.double({ min: 0, max: 1, noNaN: true }),
        fc.double({ min: 0.01, max: 1, noNaN: true }),
        ({ xs, ys }, columns, from, span) => {
          const last = xs.at(-1) ?? 0;
          const x0 = from * last;
          const x1 = x0 + Math.max(span * last, 1e-6);
          const out = decimate(xs, ys, x0, x1, columns);

          // The truth, computed independently: bucket every visible point by column.
          const truth = new Map<number, { min: number; max: number }>();
          const scale = columns / (x1 - x0);
          for (const [at, x] of xs.entries()) {
            const y = ys[at] ?? Number.NaN;
            if (x < x0 || x > x1 || Number.isNaN(y)) {
              continue;
            }
            const column = Math.min(columns, Math.floor((x - x0) * scale));
            const seen = truth.get(column);
            truth.set(column, {
              min: Math.min(seen?.min ?? y, y),
              max: Math.max(seen?.max ?? y, y),
            });
          }

          const kept = new Map<number, { min: number; max: number }>();
          for (let at = 0; at < out.length; at += 1) {
            const y = out.ys[at] ?? Number.NaN;
            if (Number.isNaN(y)) {
              continue;
            }
            const raw = out.xs[at] ?? 0;
            const column = out.merged ? raw : Math.min(columns, Math.floor((raw - x0) * scale));
            const seen = kept.get(column);
            kept.set(column, {
              min: Math.min(seen?.min ?? y, y),
              max: Math.max(seen?.max ?? y, y),
            });
          }
          for (const [column, envelope] of truth) {
            expect(kept.get(column), `column ${column}`).toEqual(envelope);
          }
          // Merged output is bounded by the width, not the input size.
          if (out.merged) {
            expect(out.length).toBeLessThanOrEqual(columns * 6 + 8);
          }
        },
      ),
    );
  });

  test("long gaps and gaps inside one column keep every later point", () => {
    const xs = Array.from({ length: 20_000 }, (_, at) => at);
    // 15k missing samples, then data: the last point must survive.
    const late = decimate(
      xs,
      xs.map((x) => (x < 15_000 ? Number.NaN : 5)),
      0,
      19_999,
      100,
    );
    expect(late.ys.subarray(0, late.length).filter((y) => y === 5).length).toBeGreaterThan(0);
    expect(late.ys[late.length - 1]).toBe(5);
    // The gap is one break, so the output stays a few points per column.
    expect(late.length).toBeLessThanOrEqual(100 * 4 + 8);
    // Every other sample missing, 200 per column.
    const ragged = decimate(
      xs,
      xs.map((x) => (x % 2 === 0 ? Number.NaN : x)),
      0,
      19_999,
      100,
    );
    expect(ragged.ys[ragged.length - 1]).toBe(19_999);
  });

  test("a NaN gap inside the window stays a break in the line", () => {
    const xs = Array.from({ length: 10_000 }, (_, at) => at);
    const ys = xs.map((x) => (x === 5_000 ? Number.NaN : Math.sin(x)));
    const out = decimate(xs, ys, 0, 9_999, 100);
    expect(out.merged).toBe(true);
    expect([...out.ys.subarray(0, out.length)].some((y) => Number.isNaN(y))).toBe(true);
  });

  test("a single-sample spike in 100k points survives at 300 columns", () => {
    const xs = Array.from({ length: 100_000 }, (_, at) => at);
    const ys = xs.map((x) => (x === 61_337 ? 500 : 1));
    const out = decimate(xs, ys, 0, 99_999, 300);
    expect(Math.max(...out.ys.subarray(0, out.length))).toBe(500);
    expect(out.length).toBeLessThan(1_300);
  });

  test("bounds find the window in sorted xs with repeats", () => {
    const xs = [1, 2, 2, 2, 5];
    expect(lowerBound(xs, 2)).toBe(1);
    expect(upperBound(xs, 2)).toBe(4);
    expect(lowerBound(xs, 6)).toBe(5);
    expect(upperBound(xs, 0)).toBe(0);
  });
});
