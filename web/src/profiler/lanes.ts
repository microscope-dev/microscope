/**
 * The time-based answers (profileTimeline, profileZones, syscallHeatmap) and their conversion
 * into the timeline's lanes and the heatmap's grid. Charts take milliseconds from the
 * capture's start; the engine answers in nanoseconds.
 */
import type { HeatGrid } from "../charts/heatmap";
import { buildLane, type Lane, type Span } from "../charts/timeline/data";
import { formatWeight, type ThreadInfo } from "./model";
import type { Window } from "./state";

export const NS_PER_MS = 1e6;

export interface TimelineAnswer {
  range: [number, number];
  lanes: {
    thread: number | null;
    weights: number[];
    blocked: number[];
    preempted: number[];
    syscalls: number[];
    failed: number[];
    waits: { call: string; start: number; end: number }[];
  }[];
}

export interface ZonesAnswer {
  range: [number, number];
  blocks: number;
  names: string[];
}

export interface HeatmapAnswer {
  start: number;
  width: number;
  rows: number;
  counts: number[];
  most: number;
}

/** Lane colors, one per kind of span. */
export const KIND = { running: 1, failed: 2, blocked: 3, preempted: 4, syscalls: 5, wait: 6 };

/**
 * Runs of non-empty buckets as spans: bucket i covers range[0] + i * step, and neighbors
 * merge, so a busy thread is one span rather than hundreds.
 */
export function runs(
  values: readonly number[],
  range: readonly [number, number],
  name: string,
  kind: number,
  depth: number,
): Span[] {
  const step = (range[1] - range[0]) / Math.max(1, values.length);
  const spans: Span[] = [];
  let from = -1;
  for (let at = 0; at <= values.length; at += 1) {
    const busy = (values[at] ?? 0) > 0;
    if (busy && from < 0) {
      from = at;
    } else if (!busy && from >= 0) {
      spans.push({
        start: (range[0] + from * step) / NS_PER_MS,
        end: (range[0] + at * step) / NS_PER_MS,
        name,
        kind,
        depth,
      });
      from = -1;
    }
  }
  return spans;
}

/**
 * A thread's name by its row. The summary lists only threads that did something, so a
 * thread's place in that list is not its row.
 */
export function threadLabel(threads: readonly ThreadInfo[], row: number | null): string {
  const thread = row === null ? undefined : threads.find((each) => each.row === row);
  if (!thread) {
    return row === null ? "no thread" : `thread ${row}`;
  }
  return thread.name ? `${thread.name} (${thread.tid})` : `thread ${thread.tid}`;
}

/**
 * One lane a thread: on-CPU in the top row, off-CPU below it, then syscalls and the long
 * waits inside them, each named for its call.
 */
export function threadLanes(answer: TimelineAnswer, threads: readonly ThreadInfo[]): Lane[] {
  return answer.lanes.map((lane) => {
    const spans = [
      ...runs(lane.weights, answer.range, "running", KIND.running, 0),
      ...runs(lane.blocked, answer.range, "blocked", KIND.blocked, 1),
      ...runs(lane.preempted, answer.range, "preempted", KIND.preempted, 1),
      ...runs(lane.syscalls, answer.range, "syscalls", KIND.syscalls, 2),
      ...runs(lane.failed, answer.range, "failed syscalls", KIND.failed, 3),
      ...lane.waits.map((wait) => ({
        start: wait.start / NS_PER_MS,
        end: wait.end / NS_PER_MS,
        name: wait.call,
        kind: KIND.wait,
        depth: 4,
      })),
    ];
    return buildLane(`thread-${lane.thread ?? "none"}`, threadLabel(threads, lane.thread), spans);
  });
}

/**
 * profileZones' binary columns, n blocks each: start, end, covered, blocked, and preempted
 * (f64 ns from the capture's start), then thread, depth, and name (u32), then count, flags,
 * and chosen (u32). Returns one lane of zones a thread that has any.
 */
export function zoneLanes(
  answer: ZonesAnswer,
  binary: Uint8Array,
  threads: readonly ThreadInfo[],
): Lane[] {
  const n = answer.blocks;
  const need = n * (5 * 8 + 6 * 4);
  if (n === 0 || binary.byteLength < need) {
    return [];
  }
  const view = new DataView(binary.buffer, binary.byteOffset, binary.byteLength);
  const f64 = (column: number, at: number) => view.getFloat64((column * n + at) * 8, true);
  const u32 = (column: number, at: number) =>
    view.getUint32(5 * 8 * n + (column * n + at) * 4, true);

  const byThread = new Map<number, Span[]>();
  for (let at = 0; at < n; at += 1) {
    const name = u32(2, at);
    const thread = u32(0, at);
    const spans = byThread.get(thread) ?? [];
    spans.push({
      start: f64(0, at) / NS_PER_MS,
      end: f64(1, at) / NS_PER_MS,
      name: answer.names[name] ?? "zone",
      kind: (name % 8) + 1,
      depth: u32(1, at),
    });
    byThread.set(thread, spans);
  }
  return [...byThread.entries()]
    .toSorted(([a], [b]) => a - b)
    .map(([thread, spans]) =>
      buildLane(`zones-${thread}`, `${threadLabel(threads, thread)} zones`, spans),
    );
}

/** A brushed range in milliseconds as a window in whole nanoseconds, or null if empty. */
export function windowOf(range: { x0: number; x1: number } | null): Window | null {
  if (!range) {
    return null;
  }
  const start = Math.max(0, Math.round(Math.min(range.x0, range.x1) * NS_PER_MS));
  const end = Math.round(Math.max(range.x0, range.x1) * NS_PER_MS);
  return end > start ? { start, end } : null;
}

/**
 * The latency heatmap as a grid, slowest bucket on top and only the buckets from the fastest
 * to the slowest call, so a few rows of data fill the chart. Bucket b holds calls that took
 * [2^(b-1), 2^b) ns.
 */
export function latencyGrid(answer: HeatmapAnswer): HeatGrid {
  const rows = answer.rows;
  const cols = rows > 0 ? Math.floor(answer.counts.length / rows) : 0;
  let low = rows;
  let high = -1;
  for (let col = 0; col < cols; col += 1) {
    for (let row = 0; row < rows; row += 1) {
      if ((answer.counts[col * rows + row] ?? 0) > 0) {
        low = Math.min(low, row);
        high = Math.max(high, row);
      }
    }
  }
  const kept = high < low ? 0 : high - low + 1;
  const values = new Float64Array(kept * cols);
  const rowLabels: string[] = [];
  for (let out = 0; out < kept; out += 1) {
    const bucket = high - out;
    const edge = 2 ** bucket;
    rowLabels.push(`< ${edge < 1000 ? `${edge} ns` : formatWeight(edge, "nanoseconds")}`);
    for (let col = 0; col < cols; col += 1) {
      values[out * cols + col] = answer.counts[col * rows + bucket] ?? 0;
    }
  }
  return {
    rows: kept,
    cols,
    values,
    rowLabels,
    x0: answer.start / NS_PER_MS,
    step: answer.width / NS_PER_MS,
  };
}

/** A heatmap column's time window, for picking it to filter the other panes. */
export function columnWindow(answer: HeatmapAnswer, col: number): Window {
  const start = Math.max(0, answer.start + col * answer.width);
  return { start, end: answer.start + (col + 1) * answer.width };
}
