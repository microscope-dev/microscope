import { hairline, snap } from "../canvas";
import type { ChartColors } from "../theme";
import { type FlameData, firstEndingAfter, lineage } from "./data";

/** flame grows up from the root at the bottom; icicle hangs down from the root at the top. */
export type Orientation = "flame" | "icicle";

export interface FlameFrame {
  /** Canvas size in device pixels. */
  width: number;
  height: number;
  dpr: number;
  data: FlameData;
  /** The zoomed frame: it fills the width, and its ancestors span above or below it. */
  focus: number;
  orientation: Orientation;
  /** Row height and vertical scroll offset, in CSS pixels. */
  rowHeight: number;
  scroll: number;
  colors: ChartColors;
  /** Search matches, one flag per frame; null when not searching. */
  hits: Uint8Array | null;
  hover: number;
  selected: number;
}

/** What hit testing needs to know about the last draw. */
export interface FlameLayout {
  dpr: number;
  width: number;
  rowHeight: number;
  scroll: number;
  orientation: Orientation;
  rows: number;
  /**
   * CSS px above the first row. A flame shorter than its canvas sits on the bottom edge, so
   * its root is where the eye looks for it.
   */
  pad: number;
  focus: number;
  x0: number;
  scale: number;
}

/** Frames narrower than this many device pixels merge with their neighbors into one block. */
const MERGE = 2;

/** How tall the drawing is in CSS pixels: one row per depth. */
export function contentHeight(data: FlameData, rowHeight: number): number {
  return data.levels.length * rowHeight;
}

function rowTop(
  layout: Pick<FlameLayout, "orientation" | "rows" | "rowHeight" | "pad">,
  depth: number,
) {
  return layout.orientation === "icicle"
    ? layout.pad + depth * layout.rowHeight
    : layout.pad + (layout.rows - 1 - depth) * layout.rowHeight;
}

function hash(value: string): number {
  let out = 2_166_136_261;
  for (let at = 0; at < value.length; at += 1) {
    out = Math.imul(out ^ (value.codePointAt(at) ?? 0), 16_777_619);
  }
  return out >>> 0;
}

/** Diff color bucket from the change in a frame's share of samples: -3 to 3, 0 is no change. */
export function diffBucket(data: FlameData, frame: number): number {
  if (!data.base) {
    return 0;
  }
  const headRoot = data.total[0] ?? 0;
  const baseRoot = data.base[0] ?? 0;
  const head = headRoot > 0 ? (data.total[frame] ?? 0) / headRoot : 0;
  const base = baseRoot > 0 ? (data.base[frame] ?? 0) / baseRoot : 0;
  if (base === 0) {
    return head > 0 ? 3 : 0;
  }
  const change = head / base - 1;
  const size = Math.abs(change);
  const step = size >= 0.5 ? 3 : size >= 0.15 ? 2 : size >= 0.03 ? 1 : 0;
  return change < 0 ? -step : step;
}

export function drawFlame(ctx: CanvasRenderingContext2D, frame: FlameFrame): FlameLayout {
  const { data, dpr, colors, focus } = frame;
  const x0 = data.start[focus] ?? 0;
  const span = Math.max(data.total[focus] ?? 0, Number.MIN_VALUE);
  const scale = frame.width / span;
  const layout: FlameLayout = {
    dpr,
    width: frame.width,
    rowHeight: frame.rowHeight,
    scroll: frame.scroll,
    orientation: frame.orientation,
    rows: data.levels.length,
    pad:
      frame.orientation === "flame"
        ? Math.max(0, frame.height / dpr - contentHeight(data, frame.rowHeight))
        : 0,
    focus,
    x0,
    scale,
  };
  const rowH = Math.round(frame.rowHeight * dpr);
  const gap = hairline(dpr);
  const top = (depth: number) => Math.round((rowTop(layout, depth) - frame.scroll) * dpr);
  const visible = (depth: number) => {
    const y = top(depth);
    return y + rowH > 0 && y < frame.height;
  };

  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.fillStyle = colors.surface;
  ctx.fillRect(0, 0, frame.width, frame.height);
  ctx.font = `${Math.round(11 * dpr)}px ${colors.mono}`;
  // Turns ligatures off, so a frame named operator!= keeps its own characters.
  ctx.textRendering = "optimizeSpeed";
  ctx.textBaseline = "middle";
  ctx.textAlign = "left";
  const charWidth = ctx.measureText("M").width;
  const pad = Math.round(4 * dpr);

  const fillOf = (at: number): [string, number] => {
    if (frame.hits) {
      return frame.hits[at] ? [colors.accent, 0.55] : [colors.muted, 0.15];
    }
    if (data.base) {
      return [colors.diff[diffBucket(data, at) + 3] ?? colors.muted, 0.7];
    }
    const name = data.names[data.name[at] ?? 0] ?? "";
    return [colors.series[hash(name) % colors.series.length] ?? colors.muted, 0.45];
  };

  const labels: { x: number; y: number; text: string }[] = [];
  const box = (at: number, x: number, w: number, y: number) => {
    const [color, alpha] = fillOf(at);
    ctx.globalAlpha = alpha;
    ctx.fillStyle = color;
    ctx.fillRect(x, y, w, rowH - gap);
    const fits = Math.floor((w - pad * 2) / charWidth);
    if (fits >= 3) {
      const name = data.names[data.name[at] ?? 0] ?? "";
      labels.push({
        x: x + pad,
        y: y + (rowH - gap) / 2,
        text: name.length <= fits ? name : `${name.slice(0, fits - 1)}…`,
      });
    }
  };

  // Ancestors of the focus span the full width.
  for (const at of lineage(data, focus)) {
    const depth = data.depth[at] ?? 0;
    if (depth < (data.depth[focus] ?? 0) && visible(depth)) {
      box(at, 0, frame.width, top(depth));
    }
  }

  // The focus and everything under it, scaled to the width. Runs of frames too thin to see
  // become one muted block, so the work per row is bounded by the width, not the frame count.
  for (let depth = data.depth[focus] ?? 0; depth < data.levels.length; depth += 1) {
    const level = data.levels[depth];
    if (!level || !visible(depth)) {
      continue;
    }
    const y = top(depth);
    let runFrom = -1;
    let runTo = -1;
    const flushRun = () => {
      if (runTo > runFrom) {
        ctx.globalAlpha = 0.3;
        ctx.fillStyle = colors.muted;
        ctx.fillRect(runFrom, y, Math.max(1, runTo - runFrom), rowH - gap);
      }
      runFrom = -1;
      runTo = -1;
    };
    for (let index = firstEndingAfter(data, level, x0); index < level.length; index += 1) {
      const at = level[index] ?? 0;
      const start = data.start[at] ?? 0;
      if (start >= x0 + span) {
        break;
      }
      const left = Math.max(0, (start - x0) * scale);
      const right = Math.min(frame.width, (start + (data.total[at] ?? 0) - x0) * scale);
      if (right - left < MERGE) {
        if (runFrom < 0 || left - runTo > 1) {
          flushRun();
          runFrom = Math.floor(left);
        }
        runTo = Math.ceil(right);
        continue;
      }
      flushRun();
      const x = Math.round(left);
      box(at, x, Math.round(right) - x - gap, y);
    }
    flushRun();
  }

  ctx.globalAlpha = 1;
  ctx.fillStyle = colors.ink;
  for (const label of labels) {
    ctx.fillText(label.text, label.x, label.y);
  }

  const outline = (at: number, color: string) => {
    if (at < 0 || at >= data.count) {
      return;
    }
    const depth = data.depth[at] ?? 0;
    const inside = depth < (data.depth[focus] ?? 0);
    // Above the focus only its own ancestors are drawn; another branch's frame is off screen.
    if (inside && !lineage(data, focus).includes(at)) {
      return;
    }
    const left = inside ? 0 : Math.max(0, ((data.start[at] ?? 0) - x0) * scale);
    const right = inside
      ? frame.width
      : Math.min(frame.width, ((data.start[at] ?? 0) + (data.total[at] ?? 0) - x0) * scale);
    if (right <= left) {
      return;
    }
    const line = hairline(dpr);
    ctx.strokeStyle = color;
    ctx.lineWidth = line;
    ctx.strokeRect(
      snap(left, line),
      snap(top(depth), line),
      Math.max(1, Math.round(right - left) - line - gap),
      rowH - gap - line,
    );
  };
  outline(frame.hover, colors.muted);
  outline(frame.selected, colors.ink);
  return layout;
}

/** The frame under a CSS point on the canvas, or -1. */
export function hitTest(data: FlameData, layout: FlameLayout, cssX: number, cssY: number): number {
  const content = cssY + layout.scroll - layout.pad;
  const row = Math.floor(content / layout.rowHeight);
  const depth = layout.orientation === "icicle" ? row : layout.rows - 1 - row;
  const focusDepth = data.depth[layout.focus] ?? 0;
  if (depth < 0 || depth >= layout.rows || cssX < 0 || cssX * layout.dpr > layout.width) {
    return -1;
  }
  if (depth < focusDepth) {
    return lineage(data, layout.focus)[depth] ?? -1;
  }
  const level = data.levels[depth];
  if (!level) {
    return -1;
  }
  const x = layout.x0 + (cssX * layout.dpr) / layout.scale;
  const frame = level[firstEndingAfter(data, level, x)];
  return frame !== undefined && (data.start[frame] ?? 0) <= x ? frame : -1;
}

/** The top of a depth's row in CSS content pixels, for scrolling a frame into view. */
export function rowOffset(
  data: FlameData,
  orientation: Orientation,
  rowHeight: number,
  depth: number,
) {
  // Scrolling only matters once the drawing is taller than the canvas, where there is no pad.
  return rowTop({ orientation, rows: data.levels.length, rowHeight, pad: 0 }, depth);
}
