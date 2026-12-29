/**
 * The dock's layout: an immutable tree of splits and tab groups. Every operation returns a new
 * tree in normal form, so the UI can render it directly and tests can check it with validate().
 *
 * Normal form: a split has at least two children, never directly holds a split of the same
 * direction, and its sizes are positive fractions that sum to 1. A group holds at least one
 * pane, and its active pane is one of them. Each pane appears at most once.
 */

export type PaneId = string;

export interface Group {
  readonly kind: "group";
  readonly panes: readonly PaneId[];
  readonly active: PaneId;
}

/** row lays children out left to right; column lays them out top to bottom. */
export type Direction = "row" | "column";

export interface Split {
  readonly kind: "split";
  readonly dir: Direction;
  readonly children: readonly LayoutNode[];
  readonly sizes: readonly number[];
}

export type LayoutNode = Group | Split;

/** The root is null when every pane is closed. */
export type Layout = LayoutNode | null;

export type Zone = "left" | "right" | "top" | "bottom" | "center";

/** A child index at each level, from the root down. */
export type Path = readonly number[];

/** The smallest share a resize leaves either neighbor with. */
export const MIN_SIZE = 0.05;

const EPSILON = 1e-9;

export function group(panes: readonly PaneId[], active?: PaneId): Group {
  const first = panes[0];
  if (first === undefined) {
    throw new Error("a group needs at least one pane");
  }
  return { kind: "group", panes, active: active ?? first };
}

/** Builds a split, normalizing its sizes. Mostly for presets and tests. */
export function split(dir: Direction, children: readonly LayoutNode[], sizes?: readonly number[]) {
  return normalize({
    kind: "split",
    dir,
    children,
    sizes: sizes ?? children.map(() => 1 / children.length),
  });
}

/** Every pane in reading order: depth first, each group's tabs left to right. */
export function panesOf(layout: Layout): PaneId[] {
  const out: PaneId[] = [];
  const walk = (node: LayoutNode) => {
    if (node.kind === "group") {
      out.push(...node.panes);
    } else {
      node.children.forEach(walk);
    }
  };
  if (layout) {
    walk(layout);
  }
  return out;
}

/** Every group in reading order. */
export function groupsOf(layout: Layout): Group[] {
  const out: Group[] = [];
  const walk = (node: LayoutNode) => {
    if (node.kind === "group") {
      out.push(node);
    } else {
      node.children.forEach(walk);
    }
  };
  if (layout) {
    walk(layout);
  }
  return out;
}

function groupOf(layout: Layout, pane: PaneId): Group | null {
  return groupsOf(layout).find((each) => each.panes.includes(pane)) ?? null;
}

function scale(sizes: readonly number[]): number[] {
  const sum = sizes.reduce((total, size) => total + size, 0);
  // Sizes that already sum to 1 stay as they are, so loading a saved layout is exact.
  return Math.abs(sum - 1) < 1e-9 ? [...sizes] : sizes.map((size) => size / sum);
}

/**
 * Restores normal form one level down: splits with one child collapse into it, and a child
 * split in the same direction merges into its parent, keeping every leaf's on-screen share.
 */
function normalize(node: LayoutNode): LayoutNode {
  if (node.kind === "group") {
    return node;
  }
  const children: LayoutNode[] = [];
  const sizes: number[] = [];
  for (const [at, raw] of node.children.entries()) {
    const child = normalize(raw);
    const size = node.sizes[at] ?? 0;
    if (child.kind === "split" && child.dir === node.dir) {
      children.push(...child.children);
      sizes.push(...child.sizes.map((each) => each * size));
    } else {
      children.push(child);
      sizes.push(size);
    }
  }
  const only = children[0];
  if (children.length === 1 && only) {
    return only;
  }
  return { kind: "split", dir: node.dir, children, sizes: scale(sizes) };
}

/** Removes a pane, dropping its group when it empties and giving its space to the siblings. */
export function close(layout: Layout, pane: PaneId): Layout {
  const walk = (node: LayoutNode): LayoutNode | null => {
    if (node.kind === "group") {
      const at = node.panes.indexOf(pane);
      if (at === -1) {
        return node;
      }
      const panes = node.panes.filter((each) => each !== pane);
      const fallback = panes[Math.min(at, panes.length - 1)];
      if (fallback === undefined) {
        return null;
      }
      return { kind: "group", panes, active: node.active === pane ? fallback : node.active };
    }
    const children: LayoutNode[] = [];
    const sizes: number[] = [];
    let changed = false;
    for (const [at, child] of node.children.entries()) {
      const next = walk(child);
      changed ||= next !== child;
      if (next) {
        children.push(next);
        sizes.push(node.sizes[at] ?? 0);
      }
    }
    if (!changed) {
      return node;
    }
    if (children.length === 0) {
      return null;
    }
    return normalize({ kind: "split", dir: node.dir, children, sizes: scale(sizes) });
  };
  return layout ? walk(layout) : null;
}

/** Makes a pane its group's visible tab. */
export function activate(layout: Layout, pane: PaneId): Layout {
  const walk = (node: LayoutNode): LayoutNode => {
    if (node.kind === "group") {
      return node.panes.includes(pane) && node.active !== pane ? { ...node, active: pane } : node;
    }
    const children = node.children.map(walk);
    return children.every((child, at) => child === node.children[at])
      ? node
      : { ...node, children };
  };
  return layout ? walk(layout) : null;
}

const ZONE_DIR: Record<Exclude<Zone, "center">, Direction> = {
  left: "row",
  right: "row",
  top: "column",
  bottom: "column",
};

/**
 * Moves a pane next to the group that holds target: into it as a tab for center, or into a new
 * group on one of its edges. The pane may be new, or already elsewhere in the layout.
 */
export function dock(
  layout: Layout,
  pane: PaneId,
  target: PaneId,
  zone: Zone,
  before?: PaneId,
): Layout {
  if (pane === target) {
    // Dropping a pane on itself: a no-op, except splitting it out of a shared group.
    const home = groupOf(layout, pane);
    if (zone === "center" || !home || home.panes.length === 1) {
      return layout;
    }
    const other = home.panes.find((each) => each !== pane);
    return other === undefined ? layout : dock(layout, pane, other, zone);
  }
  const without = close(layout, pane);
  if (!groupOf(without, target)) {
    return layout;
  }
  const insert = (node: LayoutNode): LayoutNode => {
    if (node.kind === "group") {
      if (!node.panes.includes(target)) {
        return node;
      }
      if (zone === "center") {
        const panes = [...node.panes];
        const index = before === undefined ? -1 : panes.indexOf(before);
        panes.splice(index === -1 ? panes.length : index, 0, pane);
        return group(panes, pane);
      }
      const fresh = group([pane]);
      const leading = zone === "left" || zone === "top";
      return {
        kind: "split",
        dir: ZONE_DIR[zone],
        children: leading ? [fresh, node] : [node, fresh],
        sizes: [0.5, 0.5],
      };
    }
    return normalize({ ...node, children: node.children.map(insert) });
  };
  return without ? normalize(insert(without)) : null;
}

/**
 * Opens a pane that is not in the layout: as a tab next to near when given, otherwise in a new
 * group on the right. Returns the layout unchanged when the pane is already open.
 */
export function open(layout: Layout, pane: PaneId, near?: PaneId): Layout {
  if (panesOf(layout).includes(pane)) {
    return activate(layout, pane);
  }
  if (!layout) {
    return group([pane]);
  }
  if (near !== undefined && groupOf(layout, near)) {
    return dock(layout, pane, near, "center");
  }
  return normalize({ kind: "split", dir: "row", children: [layout, group([pane])], sizes: [3, 1] });
}

export function nodeAt(layout: Layout, path: Path): LayoutNode | null {
  let node: LayoutNode | null = layout;
  for (const at of path) {
    node = node?.kind === "split" ? (node.children[at] ?? null) : null;
  }
  return node;
}

/**
 * Moves the boundary after child `handle` of the split at path by delta (a fraction of the
 * split). Each neighbor keeps at least MIN_SIZE, or its current size if already smaller.
 */
export function resize(layout: Layout, path: Path, handle: number, delta: number): Layout {
  const target = nodeAt(layout, path);
  if (!layout || target?.kind !== "split" || !Number.isFinite(delta)) {
    return layout;
  }
  const left = target.sizes[handle];
  const right = target.sizes[handle + 1];
  if (left === undefined || right === undefined) {
    return layout;
  }
  const pair = left + right;
  const leftMin = Math.min(MIN_SIZE, left);
  const rightMin = Math.min(MIN_SIZE, right);
  const nextLeft = Math.min(Math.max(left + delta, leftMin), pair - rightMin);
  if (Math.abs(nextLeft - left) < EPSILON) {
    return layout;
  }
  const sizes = target.sizes.slice();
  sizes[handle] = nextLeft;
  sizes[handle + 1] = pair - nextLeft;
  const replace = (node: LayoutNode, depth: number): LayoutNode => {
    if (depth === path.length || node.kind === "group") {
      return { ...target, sizes };
    }
    const at = path[depth] ?? -1;
    return {
      ...node,
      children: node.children.map((child, index) =>
        index === at ? replace(child, depth + 1) : child,
      ),
    };
  };
  return replace(layout, 0);
}

export interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** Where each group sits in the unit square, in reading order. */
export function rectsOf(layout: Layout): { group: Group; rect: Rect }[] {
  const out: { group: Group; rect: Rect }[] = [];
  const walk = (node: LayoutNode, rect: Rect) => {
    if (node.kind === "group") {
      out.push({ group: node, rect });
      return;
    }
    let offset = 0;
    for (const [at, child] of node.children.entries()) {
      const size = node.sizes[at] ?? 0;
      walk(
        child,
        node.dir === "row"
          ? { x: rect.x + offset * rect.w, y: rect.y, w: size * rect.w, h: rect.h }
          : { x: rect.x, y: rect.y + offset * rect.h, w: rect.w, h: size * rect.h },
      );
      offset += size;
    }
  };
  if (layout) {
    walk(layout, { x: 0, y: 0, w: 1, h: 1 });
  }
  return out;
}

export type Heading = "left" | "right" | "up" | "down";

/**
 * Moves a pane one step with the keyboard: into the nearest group that way as a tab, or, at
 * the layout's edge, out of a shared group into its own split on that side.
 */
export function nudge(layout: Layout, pane: PaneId, heading: Heading): Layout {
  const placed = rectsOf(layout);
  const from = placed.find((each) => each.group.panes.includes(pane));
  if (!from) {
    return layout;
  }
  const { rect } = from;
  const cx = rect.x + rect.w / 2;
  const cy = rect.y + rect.h / 2;
  let best: { group: Group; score: number } | null = null;
  for (const each of placed) {
    if (each === from) {
      continue;
    }
    const other = each.rect;
    const overlaps =
      heading === "left" || heading === "right"
        ? other.y < rect.y + rect.h - EPSILON && other.y + other.h > rect.y + EPSILON
        : other.x < rect.x + rect.w - EPSILON && other.x + other.w > rect.x + EPSILON;
    const gap = {
      left: rect.x - (other.x + other.w),
      right: other.x - (rect.x + rect.w),
      up: rect.y - (other.y + other.h),
      down: other.y - (rect.y + rect.h),
    }[heading];
    if (!overlaps || gap < -EPSILON) {
      continue;
    }
    const across =
      heading === "left" || heading === "right"
        ? Math.abs(other.y + other.h / 2 - cy)
        : Math.abs(other.x + other.w / 2 - cx);
    const score = gap * 10 + across;
    if (!best || score < best.score) {
      best = { group: each.group, score };
    }
  }
  if (best) {
    return dock(layout, pane, best.group.active, "center");
  }
  const zone = ({ left: "left", right: "right", up: "top", down: "bottom" } as const)[heading];
  return dock(layout, pane, pane, zone);
}

/** Lists every way the layout breaks normal form; empty means valid. */
export function validate(layout: Layout): string[] {
  const problems: string[] = [];
  const seen = new Set<PaneId>();
  const walk = (node: LayoutNode, parent: Direction | null, where: string) => {
    if (node.kind === "group") {
      if (node.panes.length === 0) {
        problems.push(`${where}: empty group`);
      }
      if (!node.panes.includes(node.active)) {
        problems.push(`${where}: active pane ${node.active} is not in the group`);
      }
      for (const pane of node.panes) {
        if (seen.has(pane)) {
          problems.push(`${where}: pane ${pane} appears twice`);
        }
        seen.add(pane);
      }
      return;
    }
    if (node.children.length < 2) {
      problems.push(`${where}: split with ${node.children.length} children`);
    }
    if (node.dir === parent) {
      problems.push(`${where}: ${node.dir} split inside a ${parent} split`);
    }
    if (node.sizes.length !== node.children.length) {
      problems.push(`${where}: ${node.sizes.length} sizes for ${node.children.length} children`);
    }
    if (node.sizes.some((size) => !Number.isFinite(size) || size <= 0)) {
      problems.push(`${where}: bad sizes ${node.sizes.join(", ")}`);
    }
    const sum = node.sizes.reduce((total, size) => total + size, 0);
    if (Math.abs(sum - 1) > 1e-6) {
      problems.push(`${where}: sizes sum to ${sum}`);
    }
    for (const [at, child] of node.children.entries()) {
      walk(child, node.dir, `${where}/${at}`);
    }
  };
  if (layout) {
    walk(layout, null, "root");
  }
  return problems;
}

/**
 * Reads a stored layout. Anything malformed gives null, so the caller falls back to a preset;
 * panes the workspace no longer has are dropped.
 */
export function parseLayout(raw: unknown, known: ReadonlySet<PaneId>): Layout {
  const seen = new Set<PaneId>();
  const read = (value: unknown, depth: number): LayoutNode | null | "bad" => {
    if (depth > 32 || typeof value !== "object" || value === null) {
      return "bad";
    }
    const node = value as Record<string, unknown>;
    if (node.kind === "group") {
      if (!Array.isArray(node.panes) || typeof node.active !== "string") {
        return "bad";
      }
      const panes: PaneId[] = [];
      for (const pane of node.panes as unknown[]) {
        if (typeof pane !== "string") {
          return "bad";
        }
        if (known.has(pane) && !seen.has(pane)) {
          seen.add(pane);
          panes.push(pane);
        }
      }
      if (panes.length === 0) {
        return null;
      }
      return group(panes, panes.includes(node.active) ? node.active : undefined);
    }
    if (node.kind !== "split" || (node.dir !== "row" && node.dir !== "column")) {
      return "bad";
    }
    const { children: rawChildren, sizes: rawSizes } = node;
    if (
      !Array.isArray(rawChildren) ||
      !Array.isArray(rawSizes) ||
      rawChildren.length !== rawSizes.length
    ) {
      return "bad";
    }
    const children: LayoutNode[] = [];
    const sizes: number[] = [];
    for (const [at, rawChild] of (rawChildren as unknown[]).entries()) {
      const size: unknown = rawSizes[at];
      if (typeof size !== "number" || !Number.isFinite(size) || size <= 0) {
        return "bad";
      }
      const child = read(rawChild, depth + 1);
      if (child === "bad") {
        return "bad";
      }
      if (child) {
        children.push(child);
        sizes.push(size);
      }
    }
    if (children.length === 0) {
      return null;
    }
    return normalize({ kind: "split", dir: node.dir, children, sizes: scale(sizes) });
  };
  const result = read(raw, 0);
  return result === "bad" ? null : result;
}
