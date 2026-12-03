import { expect, test } from "vitest";

import { expectBudget, slowdownOf } from "./perf";

test("a run the reference workload cannot scale fails instead of passing any budget", () => {
  expect(slowdownOf(4.8, 2.4)).toBe(1);
  expect(() => slowdownOf(0, 0)).toThrow("no run can be scaled");
  expect(() => slowdownOf(-1, 2)).toThrow("no run can be scaled");
  expect(() => slowdownOf(Number.NaN, 2)).toThrow("no run can be scaled");

  const costs = { median: 1, p95: 1, wallMedian: 1, slowdown: 4 };
  expect(() => expectBudget("busy", costs, "median", 2)).not.toThrow();
  // 20 ms of work at 20x would count as 1 ms and pass a 2 ms budget.
  expect(() => expectBudget("absurd", { ...costs, slowdown: 20 }, "median", 2)).toThrow(
    "too slowly",
  );
});
