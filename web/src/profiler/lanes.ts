/**
 * The time-based answers (profileTimeline, profileZones, syscallHeatmap) and their conversion
 * into dashboard `Rows` for `<Visualization />`.
 */
import type { Rows } from "../dashboards/model";
import type { ThreadInfo } from "./model";
import type { Window } from "./state";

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

export interface TimelineSpan {
  startNs: number;
  endNs: number;
  name: string;
  service: string;
  status: string;
}

/**
 * Runs of non-empty buckets as spans in nanoseconds: bucket i covers range[0] + i * step,
 * and neighbors merge so a busy thread is one span rather than hundreds.
 */
export function runs(
  values: readonly number[],
  range: readonly [number, number],
  name: string,
  service: string,
  status: string,
): TimelineSpan[] {
  const step = (range[1] - range[0]) / Math.max(1, values.length);
  const spans: TimelineSpan[] = [];
  let from = -1;
  for (let at = 0; at <= values.length; at += 1) {
    const busy = (values[at] ?? 0) > 0;
    if (busy && from < 0) {
      from = at;
    } else if (!busy && from >= 0) {
      spans.push({
        startNs: Math.round(range[0] + from * step),
        endNs: Math.round(range[0] + at * step),
        name,
        service,
        status,
      });
      from = -1;
    }
  }
  return spans;
}

function threadLabel(threads: readonly ThreadInfo[], row: number | null): string {
  const thread = row === null ? undefined : threads.find((each) => each.row === row);
  if (!thread) {
    return row === null ? "no thread" : `thread ${row}`;
  }
  return thread.name ? `${thread.name} (${thread.tid})` : `thread ${thread.tid}`;
}

/** Converts thread timeline buckets into `TimelineSpan` entries. */
export function threadSpans(
  answer: TimelineAnswer,
  threads: readonly ThreadInfo[],
): TimelineSpan[] {
  const out: TimelineSpan[] = [];
  for (const lane of answer.lanes) {
    const service = threadLabel(threads, lane.thread);
    out.push(
      ...runs(lane.weights, answer.range, "running", service, "ok"),
      ...runs(lane.blocked, answer.range, "blocked", service, "warn"),
      ...runs(lane.preempted, answer.range, "preempted", service, "warn"),
      ...runs(lane.syscalls, answer.range, "syscalls", service, "ok"),
      ...runs(lane.failed, answer.range, "failed syscalls", service, "error"),
      ...lane.waits.map((wait) => ({
        startNs: Math.round(wait.start),
        endNs: Math.round(wait.end),
        name: wait.call,
        service,
        status: "warn",
      })),
    );
  }
  return out;
}

/** Decodes `profileZones` binary columns into `TimelineSpan` entries. */
export function zoneSpans(
  answer: ZonesAnswer,
  binary: Uint8Array,
  threads: readonly ThreadInfo[],
): TimelineSpan[] {
  const n = answer.blocks;
  const need = n * (5 * 8 + 6 * 4);
  if (n === 0 || binary.byteLength < need) {
    return [];
  }
  const view = new DataView(binary.buffer, binary.byteOffset, binary.byteLength);
  const f64 = (column: number, at: number) => view.getFloat64((column * n + at) * 8, true);
  const u32 = (column: number, at: number) =>
    view.getUint32(5 * 8 * n + (column * n + at) * 4, true);

  const out: TimelineSpan[] = [];
  for (let at = 0; at < n; at += 1) {
    const name = u32(2, at);
    const thread = u32(0, at);
    out.push({
      startNs: Math.round(f64(0, at)),
      endNs: Math.round(f64(1, at)),
      name: answer.names[name] ?? "zone",
      service: `${threadLabel(threads, thread)} zones`,
      status: "ok",
    });
  }
  return out;
}

/** Converts `TimelineSpan[]` into dashboard `Rows` for the built-in `timeline` visualizer. */
export function timelineRows(spans: readonly TimelineSpan[]): Rows {
  return {
    kind: "rows",
    columns: [
      { name: "time", type: "timestamp", unit: "ns" },
      { name: "duration", type: "duration", unit: "ns" },
      { name: "label", type: "string" },
      { name: "service", type: "string" },
      { name: "status", type: "string" },
    ],
    rows: spans.map((s) => [
      String(Math.max(0, s.startNs)),
      Math.max(1, s.endNs - s.startNs),
      s.name,
      s.service,
      s.status,
    ]),
    truncated: false,
  };
}

/**
 * Converts `syscallHeatmap` into dashboard `Rows` (`time`, `bucket`, `count`) for the
 * built-in `heatmap` visualizer, alongside a per-row column index map for click-to-filter.
 */
export function heatmapRows(answer: HeatmapAnswer): { rows: Rows; cols: number[] } {
  const bucketRows = answer.rows;
  const colCount = bucketRows > 0 ? Math.floor(answer.counts.length / bucketRows) : 0;
  const rows: Rows["rows"] = [];
  const cols: number[] = [];
  for (let col = 0; col < colCount; col += 1) {
    const ts = String(Math.max(0, Math.round(answer.start + col * answer.width)));
    for (let bucket = 0; bucket < bucketRows; bucket += 1) {
      const count = answer.counts[col * bucketRows + bucket] ?? 0;
      if (count > 0) {
        rows.push([ts, 2 ** bucket, count]);
        cols.push(col);
      }
    }
  }
  return {
    rows: {
      kind: "rows",
      columns: [
        { name: "time", type: "timestamp", unit: "ns" },
        { name: "bucket", type: "f64", unit: "ns" },
        { name: "count", type: "u64" },
      ],
      rows,
      truncated: false,
    },
    cols,
  };
}

/** A heatmap column's time window, for picking it to filter the other panes. */
export function columnWindow(answer: HeatmapAnswer, col: number): Window {
  const start = Math.max(0, answer.start + col * answer.width);
  return { start, end: answer.start + (col + 1) * answer.width };
}
