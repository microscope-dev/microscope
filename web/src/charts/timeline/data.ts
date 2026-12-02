/** One span on a lane, such as a thread running, a syscall, or a profiler zone. */
export interface Span {
  start: number;
  end: number;
  name: string;
  /** Categorical color 1 to 8. */
  kind: number;
  /** Nesting row inside the lane, for zones inside zones. */
  depth?: number;
}

/**
 * A lane's spans in typed arrays, split into rows by depth. Spans in one row never overlap,
 * so each row is sorted by both start and end and a binary search finds the visible ones.
 */
export interface Lane {
  id: string;
  label: string;
  start: Float64Array;
  end: Float64Array;
  kind: Uint8Array;
  name: Uint32Array;
  names: readonly string[];
  /** Span indexes for each row, sorted by start. */
  rows: readonly Int32Array[];
}

/**
 * Builds a lane. Spans that overlap an earlier one in the same row move down a row, so bad
 * input still draws every span instead of hiding one under another.
 */
export function buildLane(id: string, label: string, spans: readonly Span[]): Lane {
  const sorted = spans
    .filter(
      (span) => Number.isFinite(span.start) && Number.isFinite(span.end) && span.end >= span.start,
    )
    .toSorted((a, b) => a.start - b.start || b.end - a.end);
  const names: string[] = [];
  const lookup = new Map<string, number>();
  const lane = {
    id,
    label,
    start: new Float64Array(sorted.length),
    end: new Float64Array(sorted.length),
    kind: new Uint8Array(sorted.length),
    name: new Uint32Array(sorted.length),
    names,
  };
  const rows: number[][] = [];
  const rowEnds: number[] = [];
  for (const [at, span] of sorted.entries()) {
    lane.start[at] = span.start;
    lane.end[at] = span.end;
    lane.kind[at] = Math.max(1, Math.min(8, Math.round(span.kind)));
    let nameId = lookup.get(span.name);
    if (nameId === undefined) {
      nameId = names.length;
      names.push(span.name);
      lookup.set(span.name, nameId);
    }
    lane.name[at] = nameId;
    let row = Math.max(0, Math.floor(span.depth ?? 0));
    while ((rowEnds[row] ?? Number.NEGATIVE_INFINITY) > span.start) {
      row += 1;
    }
    (rows[row] ??= []).push(at);
    rowEnds[row] = span.end;
  }
  // Rows can be skipped by depth; fill them so row index is depth.
  return {
    ...lane,
    rows: Array.from({ length: rows.length }, (_, at) => Int32Array.from(rows[at] ?? [])),
  };
}

/** The first position in a row whose span ends after x. */
export function firstEndingAfter(lane: Lane, row: Int32Array, x: number): number {
  let lo = 0;
  let hi = row.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if ((lane.end[row[mid] ?? 0] ?? 0) <= x) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

/** The time range all lanes cover, or null when they are empty. */
export function extentOfLanes(lanes: readonly Lane[]): { x0: number; x1: number } | null {
  let x0 = Number.POSITIVE_INFINITY;
  let x1 = Number.NEGATIVE_INFINITY;
  for (const lane of lanes) {
    for (let at = 0; at < lane.start.length; at += 1) {
      x0 = Math.min(x0, lane.start[at] ?? x0);
      x1 = Math.max(x1, lane.end[at] ?? x1);
    }
  }
  return x1 >= x0 ? { x0, x1: x1 > x0 ? x1 : x0 + 1 } : null;
}
