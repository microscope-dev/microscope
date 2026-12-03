import * as fc from "fast-check";
import { expect, test } from "vitest";

import { niceDomain, niceTicks } from "../src/charts/scale";
import { yTarget } from "../src/charts/timeseries";

test("a time series' y labels stay apart however tall its pane", () => {
  fc.assert(
    fc.property(
      fc.integer({ min: 40, max: 3000 }),
      fc.double({ min: -1e6, max: 1e6, noNaN: true }),
      fc.double({ min: 1e-6, max: 1e6, noNaN: true }),
      (height, lo, span) => {
        const target = yTarget(height);
        const [y0, y1] = niceDomain(lo, lo + span, target);
        const labels = niceTicks(y0, y1, target).length;
        // A nice step can round the count up by a couple.
        expect(labels).toBeLessThanOrEqual(10);
        if (height >= 120) {
          expect(height / Math.max(1, labels - 1)).toBeGreaterThanOrEqual(30);
        }
      },
    ),
  );
});
