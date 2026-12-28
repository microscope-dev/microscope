import { assert } from "./assert";

export const MOST_SHAPES = 100_000;

export const MOST_TEXT = 4_096;

export const MOST_PIXELS = 16 * 1024 * 1024;

const MOST_PATH = 4 * 1024 * 1024;

export interface Style {
  fill?: string;
  stroke?: string;
  strokeWidth?: number;
  opacity?: number;
  dash?: number[];
  title?: string;
  select?: string;
}

export type Shape =
  | (Style & { type: "rect"; x: number; y: number; width: number; height: number; radius?: number })
  | (Style & { type: "circle"; x: number; y: number; r: number })
  | (Style & { type: "line"; x1: number; y1: number; x2: number; y2: number })
  | (Style & { type: "polyline" | "polygon"; points: ArrayLike<number> })
  | (Style & { type: "path"; d: string })
  | (Style & {
      type: "text";
      x: number;
      y: number;
      text: string;
      size?: number;
      weight?: "normal" | "bold" | number;
      family?: "sans" | "mono";
      anchor?: "start" | "middle" | "end";
      baseline?: Baseline;
    })
  | (Style & {
      type: "group";
      shapes: Shape[];
      x?: number;
      y?: number;
      scale?: number;
      rotate?: number;
    })
  | (Style & {
      type: "image";
      x: number;
      y: number;
      width: number;
      height: number;
      pixels: Uint8Array | Uint8ClampedArray;
      columns: number;
      rows: number;
      smooth?: boolean;
    });

type Baseline = "auto" | "alphabetic" | "middle" | "central" | "hanging" | "ideographic";

export interface Band {
  top: number;
  end: number;
  spans: [left: number, right: number, row: number][];
}

export interface Visualization {
  type: "visualization";
  width: number;
  height: number;
  shapes: Shape[];
  caption?: string;
  bands?: Band[];
  /** Linear timestamps at the left and right edges, in epoch nanoseconds. */
  timeAxis?: { fromNs: string; toNs: string };
}

export class VisualizationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "VisualizationError";
  }
}

const ARGUMENTS: Record<string, number> = {
  m: 2,
  l: 2,
  h: 1,
  v: 1,
  c: 6,
  s: 4,
  q: 4,
  t: 2,
  a: 7,
  z: 0,
};

export function isPathData(d: unknown): d is string {
  if (typeof d !== "string" || d.length > MOST_PATH) {
    return false;
  }
  const token =
    /\s*,?\s*(?:([MmLlHhVvCcSsQqTtAaZz])|([+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?))/uy;
  let command: string | null = null;
  let count = 0;
  let at = 0;
  const whole = () => {
    if (command === null) {
      return true;
    }
    const each = ARGUMENTS[command];
    assert(each !== undefined, "path command has an argument count");
    return each === 0 || (count > 0 && count % each === 0);
  };
  while (at < d.length) {
    token.lastIndex = at;
    const found = token.exec(d);
    if (found === null) {
      return /^\s*$/u.test(d.slice(at));
    }
    at = token.lastIndex;
    if (found[1] !== undefined) {
      if (!whole() || (command === null && found[1].toLowerCase() !== "m")) {
        return false;
      }
      command = found[1].toLowerCase();
      count = 0;
    } else if (command === null || command === "z") {
      return false;
    } else {
      count += 1;
    }
  }
  return command !== null && whole();
}

export function rowIndex(path: string): number {
  return Number(/^rows\[(0|[1-9]\d*)\]$/u.exec(path)?.[1]);
}

export function isLine(item: Shape): boolean {
  return item.type === "line" || item.type === "polyline";
}
