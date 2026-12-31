import type { Tree } from "../model";

interface Layout {
  levels: number[][];
  start: Float64Array;
  weight: Float64Array;
  total: number;
}

const layouts = new WeakMap<Tree, Layout>();
const differences = new WeakMap<Tree, Layout>();

interface FunctionCost {
  index: number;
  name: string;
  self: number;
  inclusive: number;
  baseline: number;
}
const rankings = new WeakMap<Tree, FunctionCost[]>();
const comparisons = new WeakMap<Tree, FunctionCost[]>();

function functions(tree: Tree, compare: boolean) {
  const cache = compare ? comparisons : rankings;
  const cached = cache.get(tree);
  if (cached) return cached;
  const change = (f: FunctionCost) => Math.abs(f.inclusive - f.baseline);
  if (tree.functions) {
    const exact: FunctionCost[] = tree.functions.map((f) => ({
      index: f.index,
      name: f.name,
      self: f.self,
      inclusive: f.inclusive,
      baseline: f.baseline ?? 0,
    }));
    const sorted = exact.toSorted((a, b) => (compare ? change(b) - change(a) : b.self - a.self));
    cache.set(tree, sorted);
    return sorted;
  }
  const score = (index: number) => {
    const f = tree.frames[index];
    if (!f) return 0;
    return compare ? Math.abs(f.inclusive - (f.baseline ?? 0)) : f.self;
  };
  const grouped = new Map<string, FunctionCost>();
  const active = new Set<string>();
  const path: (string | null)[] = [];
  for (const [index, frame] of tree.frames.entries()) {
    while (path.length > frame.depth) {
      const key = path.pop();
      if (key !== null && key !== undefined) active.delete(key);
    }
    // Profile keys concatenate JSON frame identities along the stack.
    const parent = frame.parent === null ? undefined : tree.frames[frame.parent]?.key;
    const key =
      parent && frame.key.startsWith(`${parent}[`) ? frame.key.slice(parent.length) : frame.key;
    const cost = grouped.get(key) ?? {
      index,
      name: frame.name,
      self: 0,
      inclusive: 0,
      baseline: 0,
    };
    cost.self += frame.self;
    if ((!compare || !active.has(key)) && score(index) > score(cost.index)) cost.index = index;
    // A recursive call's inclusive cost is already charged to the outer call.
    if (active.has(key)) path.push(null);
    else {
      cost.inclusive += frame.inclusive;
      cost.baseline += frame.baseline ?? 0;
      active.add(key);
      path.push(key);
    }
    grouped.set(key, cost);
  }
  const sorted = [...grouped.values()].toSorted((a, b) =>
    compare ? change(b) - change(a) : b.self - a.self,
  );
  cache.set(tree, sorted);
  return sorted;
}

function layout(tree: Tree, diff: boolean): Layout {
  const cache = diff ? differences : layouts;
  const cached = cache.get(tree);
  if (cached) return cached;
  const { frames } = tree;
  const weight = new Float64Array(frames.length);
  const start = new Float64Array(frames.length);
  const levels: number[][] = [];
  let total = 0;
  // Include disappeared paths in a diff, even when the parent total didn't change.
  for (let i = frames.length - 1; i >= 0; i--) {
    const frame = frames[i];
    if (!frame) continue;
    const { parent, inclusive, baseline, depth } = frame;
    if (parent !== null && (parent >= i || frames[parent]?.depth !== depth - 1))
      throw new Error("Invalid profile parent");
    const size = Math.max(inclusive, diff ? (baseline ?? 0) : 0, weight[i] ?? 0);
    weight[i] = size;
    if (parent === null) total += size;
    else weight[parent] = (weight[parent] ?? 0) + size;
  }
  const cursors = new Float64Array(frames.length + 1);
  for (const [i, { depth, parent }] of frames.entries()) {
    const slot = parent ?? frames.length;
    const x = cursors[slot] ?? 0;
    start[i] = x;
    cursors[i] = x;
    cursors[slot] = x + (weight[i] ?? 0);
    (levels[depth] ??= []).push(i);
  }
  const result = { levels, start, weight, total };
  cache.set(tree, result);
  return result;
}

export const levelHeight = 22;
export const maxFrames = 48000;
const totals = new WeakMap<Tree, { current: number; baseline: number | null }>();

export function treeSlice(
  mark: string,
  tree: Tree,
  width: number,
  offset: number,
  height: number,
  focus?: string,
) {
  const { frames } = tree;
  let profile = totals.get(tree);
  if (!profile) {
    profile = { current: 0, baseline: 0 };
    for (const frame of frames) {
      if (frame.baseline === undefined) profile.baseline = null;
      if (frame.parent !== null) continue;
      profile.current += frame.inclusive;
      if (profile.baseline !== null) profile.baseline += frame.baseline ?? 0;
    }
    totals.set(tree, profile);
  }
  const compare = mark === "comparison";
  if ((compare || mark === "differential") && profile.baseline === null)
    throw new Error(`${mark}: requires a baseline profile`);
  const units = { value: tree.unit };
  const step = levelHeight;
  const first = Math.floor(offset / step);
  const last = Math.ceil((offset + height) / step);
  const top = first * step - offset;
  function row(i: number) {
    const f = frames[i];
    if (!f) throw new Error("Missing profile frame");
    return {
      name: f.name,
      depth: f.depth,
      self: f.self,
      inclusive: f.inclusive,
      baseline: f.baseline,
    };
  }
  if (mark === "functions" || compare) {
    const costs = functions(tree, compare);
    const visible = costs.slice(first, last);
    const peak = costs[0];
    return {
      indices: visible.map((c) => c.index),
      rows: visible.map(({ name, self, inclusive, baseline }) =>
        compare ? { name, self, inclusive, baseline } : { name, self, inclusive },
      ),
      peakDelta: compare && peak ? Math.abs(peak.inclusive - peak.baseline) : 0,
      profile,
      units,
      top,
      step,
      total: costs.length * step,
    };
  }
  if (mark !== "flame" && mark !== "differential") {
    const indices = frames.slice(first, last).map((_, i) => first + i);
    return {
      indices,
      rows: indices.map((i) => row(i)),
      profile,
      units,
      top,
      step,
      total: frames.length * step,
    };
  }
  const { levels, start, weight, total } = layout(tree, mark === "differential");
  const root = focus === undefined ? -1 : frames.findIndex((f) => f.key === focus);
  if (root < 0 && focus !== undefined) throw new Error("Focused stack is no longer present");
  const base = frames[root]?.depth ?? 0;
  const left = start[root] ?? 0;
  const scale = width / ((weight[root] ?? total) || 1);
  const indices: number[] = [];
  const rows = [];
  for (let depth = first + base; depth < Math.min(levels.length, last + base); depth++) {
    for (const i of levels[depth] ?? []) {
      const from = (start[i] ?? 0) - left;
      const x = Math.max(0, Math.round(from * scale));
      if (x >= width) break;
      const end = Math.min(width, Math.round((from + (weight[i] ?? 0)) * scale));
      if (end <= x) continue;
      if (rows.length >= maxFrames) throw new Error("Too many visible frames; zoom in");
      indices.push(i);
      rows.push({ ...row(i), x, end, y: (depth - base) * step - offset });
    }
  }
  return { indices, rows, profile, units, top, step, total: (levels.length - base) * step };
}
