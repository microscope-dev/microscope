import { expect, test } from "vitest";

import { example } from "../src/dashboards/gallery/examples";
import { bundled, prepare } from "../src/dashboards/packages";
import { decodeValue } from "../src/visualize/protocol";

test.each([true, false])("gallery thumbnails and details prepare with spike=%s", (spike) => {
  for (const [id, { projection }] of bundled) {
    const result = example(projection, spike);
    for (const [width, height] of [
      [240, 95],
      [760, 360],
    ] as const) {
      const { input, indices, rowCount } = prepare(id, result, width, 0, height);
      expect(rowCount, id).toBeGreaterThan(0);
      expect(indices, id).toHaveLength(rowCount);
      const decoded = decodeValue(input.bytes) as Record<string, unknown>;
      expect(Array.isArray(decoded.rows), id).toBe(true);
    }
  }
});

test.each([true, false])(
  "latency has minute buckets and the expected breaches with spike=%s",
  (spike) => {
    const { input } = prepare("latency", example("latency", spike), 240, 0, 95);
    const decoded = decodeValue(input.bytes) as Record<string, unknown>;
    expect(decoded.units).toMatchObject({ time: "ns", value: "ms" });
    expect(decoded.rows).toContainEqual(expect.objectContaining({ value: expect.any(Number) }));
    const rows = decoded.rows as { x: number; value: number }[];
    expect(rows.every(({ x }, i) => x === i * 60e9)).toBe(true);
    expect(rows.some(({ value }) => value > 200)).toBe(spike);
    expect(rows.every(({ value }) => value < 500)).toBe(true);
  },
);
