import { expect } from "vitest";
import { cdp } from "vitest/browser";

/**
 * Budgets measured so a busy machine does not fail them, while a slower frame still does.
 *
 * A run costs the lesser of its wall time and the CPU time Chromium reports for it. When the
 * scheduler runs something else mid-run, only wall time grows; the CDP round trip that reads CPU
 * time adds only to CPU time.
 *
 * That is not enough on a busy laptop: its cores drop from 5.2 to 2.4 GHz, a thread may land on a
 * slower core, and a sibling thread shares its core, so the same frame takes 3-5x the CPU time.
 * So each run is paired with a fixed reference workload timed right after it, and costs are
 * reported in reference-machine milliseconds: the run's cost divided by how much slower the
 * reference workload ran than on the reference machine. Real extra work in a frame raises its
 * cost but not the reference workload's, so it still shows.
 *
 * Headless Chromium here draws Canvas2D in software on the page's main thread (SystemInfo reports
 * 2d_canvas as unavailable_software), so a readback such as getImageData is CPU time, not a wait
 * on the GPU process, and the lesser of wall and CPU time still counts it.
 */

/** Test options for budgets: a machine busy enough to need the corrections above is slow. */
export const PERF = { timeout: 30_000 };

let enabled = false;

/** The CPU time of the page's main thread in ms. */
async function cpuMs(): Promise<number> {
  if (!enabled) {
    await cdp().send("Performance.enable");
    enabled = true;
  }
  const { metrics } = (await cdp().send("Performance.getMetrics")) as {
    metrics: { name: string; value: number }[];
  };
  const metric = metrics.find((each) => each.name === "ThreadTime");
  if (!metric) {
    throw new Error("Chromium reports no ThreadTime metric");
  }
  return metric.value * 1000;
}

/** The reference workload's cost on an idle 5.2 GHz core of a Ryzen AI 9 HX 370. */
const REFERENCE_MS = 2.4;

/**
 * How much slower than the reference machine a run may be before its numbers mean nothing. On a
 * 24-core machine at load average 45 the suite ran about 4.5x slower, and one run up to 7.7x.
 */
const MOST_SLOWDOWN = 12;

const canvas = document.createElement("canvas");
canvas.width = 1200;
canvas.height = 300;
const scratch = Float64Array.from(
  { length: 1 << 15 },
  (_, at) => ((at * 2_654_435_761) % 1000) / 7,
);

/** Typed-array reads, float math, and branches, then a path stroked into a canvas, like a chart. */
function referenceWork(): void {
  const ctx = canvas.getContext("2d");
  if (!ctx) {
    throw new Error("no 2d context");
  }
  let acc = 0;
  for (let at = 0; at < 1 << 19; at += 1) {
    const value = scratch[at & 0x7f_ff] ?? 0;
    acc = value > acc ? acc + Math.sqrt(value) : acc - value * 0.001;
  }
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  ctx.beginPath();
  for (let at = 0; at < 10_000; at += 1) {
    ctx.lineTo(at * 0.12, 150 + ((scratch[at] ?? 0) - 71) + (acc % 1));
  }
  ctx.stroke();
  ctx.getImageData(0, 0, 1, 1);
}

/** How many times slower than the reference machine the reference workload ran. */
export function slowdownOf(wallMs: number, threadMs: number): number {
  const slowdown = Math.min(wallMs, threadMs) / REFERENCE_MS;
  if (!(slowdown > 0 && Number.isFinite(slowdown))) {
    throw new Error(
      `the reference workload took ${wallMs}ms wall and ${threadMs}ms CPU, so no run can be scaled by it`,
    );
  }
  return slowdown;
}

export interface Run {
  /** In reference-machine milliseconds. */
  cost: number;
  wall: number;
  /** How many times slower than the reference machine this one ran. */
  slowdown: number;
}

/**
 * Times `work`, then the reference workload, from a CPU reading taken just before. Three
 * readings bound the two, so a run costs two CDP round trips.
 */
async function run(work: () => void, start: number) {
  let wall = performance.now();
  work();
  wall = performance.now() - wall;
  const done = await cpuMs();

  let reference = performance.now();
  referenceWork();
  reference = performance.now() - reference;
  const end = await cpuMs();

  const slowdown = slowdownOf(reference, end - done);
  const cost = Math.min(wall, done - start) / slowdown;
  return { run: { cost, wall, slowdown } satisfies Run, end };
}

export interface Costs {
  median: number;
  p95: number;
  wallMedian: number;
  /** The median slowdown. */
  slowdown: number;
}

const sorted = (values: number[]) => values.toSorted((a, b) => a - b);

const quantile = (values: number[], share: number) =>
  values[Math.min(values.length - 1, Math.floor(values.length * share))] ?? Number.NaN;

export function costsOf(runs: readonly Run[]): Costs {
  const costs = sorted(runs.map((each) => each.cost));
  return {
    median: quantile(costs, 0.5),
    p95: quantile(costs, 0.95),
    wallMedian: quantile(sorted(runs.map((each) => each.wall)), 0.5),
    slowdown: quantile(sorted(runs.map((each) => each.slowdown)), 0.5),
  };
}

/** The run of median cost, so one run hurt or flattered by a stray core switch does not count. */
function middle(runs: readonly Run[]): Run {
  const found = runs.toSorted((a, b) => a.cost - b.cost)[runs.length >> 1];
  if (!found) {
    throw new Error("no runs");
  }
  return found;
}

/**
 * Times `frame` at positions 0 to `frames - 1` after `warmup` untimed runs, which let the JIT
 * settle. The whole sequence runs `passes` times, so stateful frames such as scrolling redo the
 * same work, and each position keeps its median run.
 */
export async function measure(
  frames: number,
  frame: (at: number) => void,
  { warmup = 10, passes = 3 } = {},
): Promise<Costs> {
  for (let at = 0; at < warmup; at += 1) {
    frame(at % frames);
    referenceWork();
  }
  const runs: Run[][] = Array.from({ length: frames }, () => []);
  let start = await cpuMs();
  for (let pass = 0; pass < passes; pass += 1) {
    for (const [position, each] of runs.entries()) {
      const next = await run(() => frame(position), start);
      each.push(next.run);
      start = next.end;
    }
  }
  return costsOf(runs.map((each) => middle(each)));
}

/** The median of `passes` runs of `work`, for work too slow to time frame by frame. */
export async function repeated(passes: number, work: () => void): Promise<Run> {
  referenceWork();
  const runs = [];
  for (let pass = 0; pass < passes; pass += 1) {
    runs.push((await run(work, await cpuMs())).run);
  }
  return middle(runs);
}

/**
 * The median of `passes` runs of `work`, which waits on something off the main thread, such as
 * a Worker. Only the main thread's CPU time counts: posting the question and taking the answer.
 */
export async function received(passes: number, work: () => Promise<unknown>): Promise<Run> {
  referenceWork();
  const runs = [];
  for (let pass = 0; pass < passes; pass += 1) {
    const start = await cpuMs();
    let wall = performance.now();
    await work();
    wall = performance.now() - wall;
    const done = await cpuMs();

    let reference = performance.now();
    referenceWork();
    reference = performance.now() - reference;
    const slowdown = slowdownOf(reference, (await cpuMs()) - done);
    runs.push({ cost: (done - start) / slowdown, wall, slowdown });
  }
  return middle(runs);
}

/**
 * Fails when `costs[stat]`, in reference-machine milliseconds, is over the budget, and logs the
 * numbers either way.
 */
export function expectBudget(
  name: string,
  costs: Costs,
  stat: "median" | "p95",
  budgetMs: number,
): void {
  const fmt = (ms: number) => (ms < 0.1 ? `${(ms * 1000).toFixed(2)}µs` : `${ms.toFixed(2)}ms`);
  const report =
    `perf ${name}: ${stat} ${fmt(costs[stat])} of a ${fmt(budgetMs)} budget ` +
    `(median ${fmt(costs.median)}, p95 ${fmt(costs.p95)}; wall median ${fmt(costs.wallMedian)} ` +
    `at ${(1 / costs.slowdown).toFixed(2)}x the reference machine's speed)`;
  // oxlint-disable-next-line no-console -- budgets report their numbers
  console.log(report);
  // Dividing by a huge slowdown would let any cost pass: the machine is far too busy, or the
  // frame's own work slows the reference workload down with it.
  expect(
    costs.slowdown,
    `${report}; the reference workload ran too slowly to judge it`,
  ).toBeLessThan(MOST_SLOWDOWN);
  expect(costs[stat], report).toBeLessThan(budgetMs);
}
