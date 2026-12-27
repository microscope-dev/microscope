//! Shared hover/selection linking and automatic tooltip outlines across sibling
//! visualizer cards that draw the same values.

import { createSignal } from "solid-js";

import type { Shape, Visualization } from "./visualization";

function tidy(value: unknown): string {
  if (typeof value === "number") {
    return Number.isFinite(value) ? String(Number(value.toPrecision(4))) : String(value);
  }
  return String(value);
}

/** Resolves a mark's `select` path against the host's input values and root paths. */
export function valueAtPath(
  inputs: Record<string, unknown>,
  paths: Record<string, string | null>,
  path: string,
): unknown {
  const entry = Object.entries(paths).find(
    ([, root]) =>
      root !== null &&
      (path === root || path.startsWith(`${root}.`) || path.startsWith(`${root}[`) || root === ""),
  );
  const rootName =
    entry?.[0] ??
    (path.startsWith("rows[") ? "rows" : path.startsWith("frames[") ? "frames" : undefined);
  if (rootName === undefined) return undefined;
  const rootPrefix = entry?.[1] ?? rootName;
  let value: unknown = inputs[rootName];
  const tail = rootPrefix === "" ? path : path.slice(rootPrefix.length);
  for (const match of tail.matchAll(/([A-Za-z_]\w*)|\[(\d+)\]/gu)) {
    const member = match[1];
    const index = match[2];
    if (value === null || typeof value !== "object") return undefined;
    if (index !== undefined) {
      value = (value as Record<number, unknown>)[Number(index)];
    } else if (member !== undefined) {
      value = Object.hasOwn(value, member) ? (value as Record<string, unknown>)[member] : undefined;
    }
  }
  return value;
}

/** Default tooltip text the host derives from a mark's value when the author omits `.tooltip()`. */
export function outlineValue(value: unknown): string | undefined {
  if (value === undefined) return undefined;
  if (value === null || typeof value !== "object") return tidy(value);
  const flat = Object.entries(value as Record<string, unknown>).filter(
    ([, v]) => v === null || typeof v !== "object",
  );
  if (flat.length === 0) return undefined;
  return flat
    .slice(0, 6)
    .map(([name, v]) => `${name}: ${tidy(v)}`)
    .join("\n");
}

function fillShapeTooltips(
  shapes: Shape[],
  inputs: Record<string, unknown>,
  paths: Record<string, string | null>,
): void {
  for (const shape of shapes) {
    if (shape.select !== undefined && shape.title === undefined) {
      const text = outlineValue(valueAtPath(inputs, paths, shape.select));
      if (text !== undefined) shape.title = text;
    }
    if (shape.type === "group") {
      fillShapeTooltips(shape.shapes, inputs, paths);
    }
  }
}

/** Populates default tooltips for marks that declare `.shows(&value)` without `.tooltip()`. */
export function enrichTooltips(
  visualization: Visualization,
  inputs: Record<string, unknown>,
  paths: Record<string, string | null>,
): Visualization {
  fillShapeTooltips(visualization.shapes, inputs, paths);
  return visualization;
}

/**
 * Coordinates shared selection, hover highlighting, and control values across
 * sibling cards in a debugger Drawings pane or dashboard Board.
 */
export function createSharedVisualState() {
  const [selected, setSelected] = createSignal<string | null>(null);
  const [hovered, setHovered] = createSignal<string | null>(null);
  const [controls, setControls] = createSignal<Record<string, number | boolean | string>>({});

  const toggleSelect = (path: string) => {
    setSelected((prev) => (prev === path ? null : path));
  };

  const setControl = (name: string, value: number | boolean | string) => {
    setControls((prev) => ({ ...prev, [name]: value }));
  };

  const reset = () => {
    setSelected(null);
    setHovered(null);
  };

  return {
    selected,
    setSelected,
    toggleSelect,
    hovered,
    setHovered,
    controls,
    setControl,
    reset,
  };
}
