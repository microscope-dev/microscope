/**
 * The shapes CaptureView answers with (crates/microscope-capture/src/view/protocol.rs), and the
 * decoding of a call tree's binary columns into the flamegraph's typed arrays.
 */
import type { FlameData } from "../charts/flame/data";
import { formatValue } from "../time/format";

export interface ProfileKey {
  name: string;
  kind: string;
  module: string | null;
  file: string | null;
  line: number | null;
}

export interface BaseWeight {
  weight: number;
  samples: number;
}

export interface TreeAnswer {
  nodes: number;
  weight: number;
  samples: number;
  keys: ProfileKey[];
  base: BaseWeight | null;
}

export interface CostRow {
  key: number;
  own: number;
  total: number;
  baseOwn: number;
  baseTotal: number;
}

export interface FunctionsAnswer {
  weight: number;
  rows: CostRow[];
  keys: readonly ProfileKey[];
  base: BaseWeight | null;
}

export interface ThreadInfo {
  row: number;
  pid: number;
  tid: number;
  name: string | null;
  samples: number;
  weight: number;
}

export interface Summary {
  id: string;
  name: string;
  program: string | null;
  unit: string;
  samples: number;
  weight: number;
  syscalls: number;
  duration: number;
  settings?: { name: string; value: string }[];
  threads: ThreadInfo[];
  zoneSites: { name: string; label: boolean; count: number; total: number }[];
}

export interface ExactFunctions {
  key: Uint32Array;
  own: Float64Array;
  total: Float64Array;
  baseOwn: Float64Array | null;
  baseTotal: Float64Array | null;
}

/**
 * A call tree in preorder, as profileTree's binary columns: own and total (f64), key and
 * depth (u32), and for a diff the base's own and total (f64): 24 or 40 bytes a node.
 */
export interface CallTree {
  count: number;
  own: Float64Array;
  total: Float64Array;
  key: Uint32Array;
  depth: Uint32Array;
  keys: readonly ProfileKey[];
  weight: number;
  baseOwn: Float64Array | null;
  baseTotal: Float64Array | null;
  baseWeight: number | null;
  /** Exact unpruned per-function totals emitted before `[other]` folding, when provided. */
  functions?: ExactFunctions | null;
}

export function decodeTree(answer: TreeAnswer, payload: Uint8Array): CallTree {
  const count = answer.nodes;
  const size = count * (answer.base ? 40 : 24);
  if (payload.byteLength !== size) {
    throw new Error(`a tree of ${count} nodes needs ${size} bytes, not ${payload.byteLength}`);
  }
  const view = new DataView(payload.buffer, payload.byteOffset, payload.byteLength);
  const f64 = (column: number) =>
    Float64Array.from({ length: count }, (_, node) =>
      view.getFloat64((column * count + node) * 8, true),
    );
  const u32 = (from: number) =>
    Uint32Array.from({ length: count }, (_, node) => view.getUint32(from + node * 4, true));
  const tree: CallTree = {
    count,
    own: f64(0),
    total: f64(1),
    key: u32(count * 16),
    depth: u32(count * 20),
    keys: answer.keys,
    weight: answer.weight,
    baseOwn: null,
    baseTotal: null,
    baseWeight: answer.base?.weight ?? null,
  };
  if (answer.base) {
    // The base columns follow the 24 bytes a node of the head's.
    const at = (column: number) =>
      Float64Array.from({ length: count }, (_, node) =>
        view.getFloat64(count * 24 + (column * count + node) * 8, true),
      );
    tree.baseOwn = at(0);
    tree.baseTotal = at(1);
  }
  for (const key of tree.key) {
    if (key >= answer.keys.length) {
      throw new Error(`a tree node names key ${key} of ${answer.keys.length}`);
    }
  }
  return tree;
}

/** The deepest flamegraph the renderer's Uint16 depths can hold. */
const MOST_DEPTH = 0xff_ff;

/**
 * The flamegraph of a call tree, under a root that holds every sample. Frames keep the tree's
 * preorder, so frame i + 1 is tree node i.
 */
export function toFlame(tree: CallTree, rootName: string): FlameData {
  const count = tree.count + 1;
  const names = [rootName, ...tree.keys.map((key) => key.name)];
  const name = new Uint32Array(count);
  const depth = new Uint16Array(count);
  const parent = new Int32Array(count);
  const start = new Float64Array(count);
  const total = new Float64Array(count);
  const self = new Float64Array(count);
  const base = tree.baseTotal ? new Float64Array(count) : null;
  // Where the next child of each frame starts.
  const cursor = new Float64Array(count);
  const levels: number[][] = [[0]];
  parent[0] = -1;
  const open = [0];
  for (let node = 0; node < tree.count; node += 1) {
    const at = (tree.depth[node] ?? 0) + 1;
    if (at > open.length || at > MOST_DEPTH) {
      throw new Error(`tree node ${node} is ${at - 1} deep under ${open.length - 1} ancestors`);
    }
    open.length = at;
    const up = open[at - 1] ?? 0;
    const frame = node + 1;
    name[frame] = (tree.key[node] ?? 0) + 1;
    depth[frame] = at;
    parent[frame] = up;
    start[frame] = cursor[up] ?? 0;
    total[frame] = tree.total[node] ?? 0;
    self[frame] = tree.own[node] ?? 0;
    cursor[up] = (cursor[up] ?? 0) + (total[frame] ?? 0);
    cursor[frame] = start[frame] ?? 0;
    if (base) {
      base[frame] = tree.baseTotal?.[node] ?? 0;
    }
    (levels[at] ??= []).push(frame);
    open.push(frame);
  }
  total[0] = cursor[0] ?? 0;
  if (base) {
    base[0] = tree.baseWeight ?? 0;
  }
  return {
    names,
    name,
    depth,
    parent,
    start,
    total,
    self,
    base,
    levels: levels.map((each) => Int32Array.from(each)),
    count,
  };
}

/** A share of a whole as a short percentage, such as 12.5%. */
export function percent(part: number, whole: number): string {
  if (whole <= 0) {
    return "0%";
  }
  const value = (part / whole) * 100;
  return `${value >= 10 || value === 0 ? value.toFixed(1) : value.toPrecision(2)}%`;
}

/** For each node of a preorder tree, the index just past its subtree. */
export function subtreeEnds(depth: ArrayLike<number>): Uint32Array {
  const count = depth.length;
  const end = new Uint32Array(count);
  const open: number[] = [];
  for (let node = 0; node < count; node += 1) {
    const at = depth[node] ?? 0;
    while (open.length > at) {
      const closed = open.pop();
      if (closed !== undefined) {
        end[closed] = node;
      }
    }
    open.push(node);
  }
  for (const node of open) {
    end[node] = count;
  }
  return end;
}

/** A weight in the capture's unit: time for nanoseconds, a count for anything else. */
export function formatWeight(value: number, unit: string): string {
  return formatValue(value, unit);
}

/** The change in a part's share between base and head, as signed percentage points. */
export function shareChange(head: number, headWhole: number, base: number, baseWhole: number) {
  const now = headWhole > 0 ? head / headWhole : 0;
  const then = baseWhole > 0 ? base / baseWhole : 0;
  return (now - then) * 100;
}

export function formatChange(points: number): string {
  if (Math.abs(points) < 0.05) {
    return "0";
  }
  return `${points > 0 ? "+" : "−"}${Math.abs(points).toFixed(1)} pts`;
}

export const EMPTY_TREE: CallTree = {
  count: 0,
  own: new Float64Array(),
  total: new Float64Array(),
  key: new Uint32Array(),
  depth: new Uint32Array(),
  keys: [],
  weight: 0,
  baseOwn: null,
  baseTotal: null,
  baseWeight: null,
};
