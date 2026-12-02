/**
 * A flamegraph in flat typed arrays. Frames are in depth-first preorder, so a frame's
 * descendants follow it directly, and every frame's samples span [start, start + total) inside
 * its parent's span. Frame 0 is the root, which holds every sample.
 */
export interface FlameData {
  /** The string table every frame's name points into. */
  names: readonly string[];
  name: Uint32Array;
  depth: Uint16Array;
  parent: Int32Array;
  start: Float64Array;
  total: Float64Array;
  self: Float64Array;
  /** Diff mode only: each frame's total in the base profile. */
  base: Float64Array | null;
  /** Frame indexes at each depth, sorted by start. */
  levels: readonly Int32Array[];
  count: number;
}

export interface Stack {
  /** Root first, leaf last. */
  frames: readonly string[];
  weight: number;
  /** Diff mode: this stack's weight in the base profile. */
  base?: number;
}

interface Node {
  name: number;
  total: number;
  self: number;
  base: number;
  children: Map<number, Node>;
}

const node = (name: number): Node => ({ name, total: 0, self: 0, base: 0, children: new Map() });

/** Builds a flamegraph from weighted stacks. Siblings sort by name, as in classic flamegraphs. */
export function fromStacks(stacks: Iterable<Stack>, rootName = "all"): FlameData {
  const names: string[] = [rootName];
  const lookup = new Map<string, number>([[rootName, 0]]);
  const intern = (value: string) => {
    let at = lookup.get(value);
    if (at === undefined) {
      at = names.length;
      names.push(value);
      lookup.set(value, at);
    }
    return at;
  };

  const root = node(0);
  let count = 1;
  let diff = false;
  for (const stack of stacks) {
    const weight = Math.max(0, stack.weight);
    const base = Math.max(0, stack.base ?? 0);
    diff ||= stack.base !== undefined;
    let here = root;
    here.total += weight;
    here.base += base;
    for (const frame of stack.frames) {
      const name = intern(frame);
      let child = here.children.get(name);
      if (!child) {
        child = node(name);
        here.children.set(name, child);
        count += 1;
      }
      child.total += weight;
      child.base += base;
      here = child;
    }
    here.self += weight;
  }

  const data: FlameData = {
    names,
    name: new Uint32Array(count),
    depth: new Uint16Array(count),
    parent: new Int32Array(count),
    start: new Float64Array(count),
    total: new Float64Array(count),
    self: new Float64Array(count),
    base: diff ? new Float64Array(count) : null,
    levels: [],
    count,
  };
  const perDepth: number[][] = [];
  let next = 0;
  // An explicit stack: real profiles can be deeper than the JS call stack allows.
  const work: { node: Node; depth: number; parent: number; start: number }[] = [
    { node: root, depth: 0, parent: -1, start: 0 },
  ];
  while (work.length > 0) {
    const item = work.pop();
    if (!item) {
      break;
    }
    const at = next;
    next += 1;
    data.name[at] = item.node.name;
    data.depth[at] = item.depth;
    data.parent[at] = item.parent;
    data.start[at] = item.start;
    data.total[at] = item.node.total;
    data.self[at] = item.node.self;
    if (data.base) {
      data.base[at] = item.node.base;
    }
    (perDepth[item.depth] ??= []).push(at);
    const children = [...item.node.children.values()].toSorted((a, b) =>
      (names[a.name] ?? "").localeCompare(names[b.name] ?? ""),
    );
    let offset = item.start;
    const placed = children.map((child) => {
      const start = offset;
      offset += child.total;
      return { node: child, depth: item.depth + 1, parent: at, start };
    });
    // Push in reverse so the first child is visited next, keeping preorder.
    work.push(...placed.toReversed());
  }
  return { ...data, levels: perDepth.map((each) => Int32Array.from(each)) };
}

// An empty name is a lone %, which escaping never produces, so it cannot look like the root.
const escape = (name: string) =>
  name === "" ? "%" : name.replaceAll("%", "%25").replaceAll(";", "%3B");

/**
 * A frame's stack below the root, as `a;b;c` with `%` and `;` escaped in names. Paths name
 * frames by what they are, not by their index, so a shared URL finds the same frame again.
 */
export function pathOf(data: FlameData, frame: number): string {
  const parts: string[] = [];
  for (let at = frame; at > 0; at = data.parent[at] ?? 0) {
    parts.push(escape(data.names[data.name[at] ?? 0] ?? ""));
  }
  return parts.toReversed().join(";");
}

/** The frame a path names, or -1 when this profile has no such stack. */
export function frameAt(data: FlameData, path: string): number {
  if (path === "") {
    return 0;
  }
  const wanted = path.split(";").map((part) => {
    if (part === "%") {
      return "";
    }
    try {
      return decodeURIComponent(part);
    } catch {
      return null;
    }
  });
  let frame = 0;
  for (const [depth, name] of wanted.entries()) {
    const level = data.levels[depth + 1];
    if (name === null || !level) {
      return -1;
    }
    const lo = data.start[frame] ?? 0;
    const hi = lo + (data.total[frame] ?? 0);
    let found = -1;
    // Children start inside the parent's span at the next depth. Matching on parent too keeps
    // zero-weight frames, which share a start with their neighbors, findable.
    for (let at = firstStartingAt(data, level, lo); at < level.length; at += 1) {
      const child = level[at] ?? 0;
      if ((data.start[child] ?? 0) > hi) {
        break;
      }
      if (data.parent[child] === frame && data.names[data.name[child] ?? 0] === name) {
        found = child;
        break;
      }
    }
    if (found === -1) {
      return -1;
    }
    frame = found;
  }
  return frame;
}

/** The first position in a depth level whose frame starts at or after x. */
function firstStartingAt(data: FlameData, level: Int32Array, x: number): number {
  let lo = 0;
  let hi = level.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if ((data.start[level[mid] ?? 0] ?? 0) < x) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

/** The first position in a depth level whose frame ends after x. */
export function firstEndingAfter(data: FlameData, level: Int32Array, x: number): number {
  let lo = 0;
  let hi = level.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    const frame = level[mid] ?? 0;
    if ((data.start[frame] ?? 0) + (data.total[frame] ?? 0) <= x) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

/** The ancestors of a frame from the root down, including the frame itself. */
export function lineage(data: FlameData, frame: number): number[] {
  const out: number[] = [];
  for (let at = frame; at >= 0; at = data.parent[at] ?? -1) {
    out.push(at);
  }
  return out.toReversed();
}

/** The frame names a search matches, as a flag per frame, and the samples they cover. */
export function search(data: FlameData, query: string): { hits: Uint8Array; samples: number } {
  const hits = new Uint8Array(data.count);
  const needle = query.trim().toLowerCase();
  if (needle === "") {
    return { hits, samples: 0 };
  }
  const nameHits = data.names.map((name) => name.toLowerCase().includes(needle));
  let samples = 0;
  // Count each matched sample once: skip frames inside a matched ancestor.
  let coveredUntil = -1;
  for (let frame = 1; frame < data.count; frame += 1) {
    if (nameHits[data.name[frame] ?? 0]) {
      hits[frame] = 1;
      const start = data.start[frame] ?? 0;
      const end = start + (data.total[frame] ?? 0);
      if (start >= coveredUntil) {
        samples += end - start;
        coveredUntil = end;
      } else if (end > coveredUntil) {
        samples += end - coveredUntil;
        coveredUntil = end;
      }
    }
  }
  return { hits, samples };
}
