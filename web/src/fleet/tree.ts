/**
 * Views of the fleet's call tree, worked out in the page from the one flame answer: the
 * function table, the bottom-up tree, and a function's callers and callees. Each carries the
 * baseline's weights when the answer is a comparison.
 */
import type { CallTree, CostRow, FunctionsAnswer } from "../profiler/model";

/** Builds a call tree from stacks, merging equal prefixes. */
class Trie {
  readonly key: number[] = [];
  readonly own: number[] = [];
  readonly baseOwn: number[] = [];
  readonly kids: number[][] = [[]];
  readonly #index = new Map<number, number>();
  readonly #width: number;

  constructor(keys: number) {
    this.#width = keys + 1;
    // Node 0 is a root above every stack; it is left out of the tree.
    this.key.push(-1);
    this.own.push(0);
    this.baseOwn.push(0);
  }

  add(path: readonly number[], own: number, baseOwn: number) {
    let node = 0;
    for (const key of path) {
      const slot = node * this.#width + key;
      let child = this.#index.get(slot);
      if (child === undefined) {
        child = this.key.length;
        this.key.push(key);
        this.own.push(0);
        this.baseOwn.push(0);
        this.kids.push([]);
        this.kids[node]?.push(child);
        this.#index.set(slot, child);
      }
      node = child;
    }
    this.own[node] = (this.own[node] ?? 0) + own;
    this.baseOwn[node] = (this.baseOwn[node] ?? 0) + baseOwn;
  }

  /** The tree in preorder, heaviest children first, as the flamegraph and tree panes take. */
  finish(from: CallTree): CallTree {
    const count = this.key.length;
    const total = Float64Array.from(this.own);
    const baseTotal = Float64Array.from(this.baseOwn);
    // Children are always added after their parent, so a reverse sweep sums each subtree.
    const parent = new Int32Array(count).fill(-1);
    for (let node = 0; node < count; node += 1) {
      for (const child of this.kids[node] ?? []) {
        parent[child] = node;
      }
    }
    for (let node = count - 1; node > 0; node -= 1) {
      const up = parent[node] ?? 0;
      total[up] = (total[up] ?? 0) + (total[node] ?? 0);
      baseTotal[up] = (baseTotal[up] ?? 0) + (baseTotal[node] ?? 0);
    }
    const out = {
      own: new Float64Array(count - 1),
      total: new Float64Array(count - 1),
      key: new Uint32Array(count - 1),
      depth: new Uint32Array(count - 1),
      baseOwn: new Float64Array(count - 1),
      baseTotal: new Float64Array(count - 1),
    };
    let at = 0;
    const heavier = (a: number, b: number) =>
      (total[b] ?? 0) - (total[a] ?? 0) || (baseTotal[b] ?? 0) - (baseTotal[a] ?? 0);
    const stack: [number, number][] = (this.kids[0] ?? [])
      .toSorted(heavier)
      .toReversed()
      .map((node) => [node, 0]);
    while (stack.length > 0) {
      const [node, depth] = stack.pop() ?? [0, 0];
      out.own[at] = this.own[node] ?? 0;
      out.total[at] = total[node] ?? 0;
      out.key[at] = this.key[node] ?? 0;
      out.depth[at] = depth;
      out.baseOwn[at] = this.baseOwn[node] ?? 0;
      out.baseTotal[at] = baseTotal[node] ?? 0;
      at += 1;
      for (const child of (this.kids[node] ?? []).toSorted(heavier).toReversed()) {
        stack.push([child, depth + 1]);
      }
    }
    const compared = from.baseTotal !== null;
    return {
      count: count - 1,
      own: out.own,
      total: out.total,
      key: out.key,
      depth: out.depth,
      keys: from.keys,
      weight: total[0] ?? 0,
      baseOwn: compared ? out.baseOwn : null,
      baseTotal: compared ? out.baseTotal : null,
      baseWeight: compared ? (baseTotal[0] ?? 0) : null,
    };
  }
}

/** Calls visit with each node and the keys from the root down to it. */
function walk(tree: CallTree, visit: (node: number, path: readonly number[]) => void) {
  const path: number[] = [];
  for (let node = 0; node < tree.count; node += 1) {
    path.length = tree.depth[node] ?? 0;
    path.push(tree.key[node] ?? 0);
    visit(node, path);
  }
}

/** Each function's self and total time. A recursive function's total counts each stack once. */
export function functionsOf(tree: CallTree): FunctionsAnswer {
  const keys = tree.keys.length;
  const seen = new Uint8Array(keys);
  const own = new Float64Array(keys);
  const total = new Float64Array(keys);
  const baseOwn = new Float64Array(keys);
  const baseTotal = new Float64Array(keys);
  // How often each function is on the path above the current node. Scanning the path instead
  // costs its depth per node, and live trees are 450k nodes about 60 deep.
  const above = new Uint32Array(keys);
  const path: number[] = [];
  for (let node = 0; node < tree.count; node += 1) {
    const depth = tree.depth[node] ?? 0;
    while (path.length > depth) {
      const left = path.pop() ?? 0;
      above[left] = (above[left] ?? 1) - 1;
    }
    const key = tree.key[node] ?? 0;
    seen[key] = 1;
    own[key] = (own[key] ?? 0) + (tree.own[node] ?? 0);
    baseOwn[key] = (baseOwn[key] ?? 0) + (tree.baseOwn?.[node] ?? 0);
    // An ancestor of the same function already counted this subtree.
    if (above[key] === 0) {
      total[key] = (total[key] ?? 0) + (tree.total[node] ?? 0);
      baseTotal[key] = (baseTotal[key] ?? 0) + (tree.baseTotal?.[node] ?? 0);
    }
    above[key] = (above[key] ?? 0) + 1;
    path.push(key);
  }
  const rows: CostRow[] = [];
  for (let key = 0; key < keys; key += 1) {
    if (seen[key] === 1) {
      rows.push({
        key,
        own: own[key] ?? 0,
        total: total[key] ?? 0,
        baseOwn: baseOwn[key] ?? 0,
        baseTotal: baseTotal[key] ?? 0,
      });
    }
  }
  return {
    weight: tree.weight,
    keys: tree.keys,
    rows,
    base: tree.baseWeight === null ? null : { weight: tree.baseWeight, samples: 0 },
  };
}

/** The tree bottom-up: where time was spent at the roots, and who called it below. */
export function invertTree(tree: CallTree): CallTree {
  const trie = new Trie(tree.keys.length);
  walk(tree, (node, path) => {
    const own = tree.own[node] ?? 0;
    const baseOwn = tree.baseOwn?.[node] ?? 0;
    if (own > 0 || baseOwn > 0) {
      trie.add(path.toReversed(), own, baseOwn);
    }
  });
  return trie.finish(tree);
}

const named = (tree: CallTree, name: string) => {
  const wanted = new Set<number>();
  for (const [at, key] of tree.keys.entries()) {
    if (key.name === name) {
      wanted.add(at);
    }
  }
  return wanted;
};

/** The index of the outermost frame of `name` in a root-first path, or -1. */
const outermost = (path: readonly number[], wanted: ReadonlySet<number>) =>
  path.findIndex((key) => wanted.has(key));

/**
 * Who calls a function: rooted at the function, each level below is the caller one frame up.
 * Every stack through it counts once, at its outermost frame of the function.
 */
export function callersOf(tree: CallTree, name: string): CallTree {
  const wanted = named(tree, name);
  const trie = new Trie(tree.keys.length);
  walk(tree, (node, path) => {
    // Only the function's outermost frames; a deeper one is inside a counted subtree.
    if (wanted.has(tree.key[node] ?? 0) && outermost(path, wanted) === path.length - 1) {
      trie.add(path.toReversed(), tree.total[node] ?? 0, tree.baseTotal?.[node] ?? 0);
    }
  });
  return trie.finish(tree);
}

/** What a function calls: its subtrees from every stack, merged under one root. */
export function calleesOf(tree: CallTree, name: string): CallTree {
  const wanted = named(tree, name);
  const trie = new Trie(tree.keys.length);
  walk(tree, (node, path) => {
    const from = outermost(path, wanted);
    const own = tree.own[node] ?? 0;
    const baseOwn = tree.baseOwn?.[node] ?? 0;
    if (from >= 0 && (own > 0 || baseOwn > 0)) {
      trie.add(path.slice(from), own, baseOwn);
    }
  });
  return trie.finish(tree);
}
