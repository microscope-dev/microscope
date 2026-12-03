import { hairline, snap } from "../canvas";
import { formatTime, timeStep, timeTicks } from "../scale";
import type { ChartColors } from "../theme";
import type { View } from "../timeseries";
import { firstEndingAfter, type Lane } from "./data";

/** The time axis's height, in CSS pixels. */
export const AXIS = 20;

/** The lane label gutter's width in CSS pixels, narrower on a phone so the spans keep room. */
export function gutterFor(cssWidth: number): number {
  return cssWidth < 480 ? 72 : 120;
}

/** `text`, cut short with an ellipsis to fit `width` in the context's font. */
export function fitLabel(ctx: CanvasRenderingContext2D, text: string, width: number): string {
  if (ctx.measureText(text).width <= width) {
    return text;
  }
  let lo = 0;
  let hi = text.length;
  // The longest prefix that fits with its ellipsis.
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (ctx.measureText(`${text.slice(0, mid)}…`).width <= width) {
      lo = mid;
    } else {
      hi = mid - 1;
    }
  }
  return lo === 0 ? "" : `${text.slice(0, lo)}…`;
}

/** The lane at a CSS y on the canvas, or -1. */
export function laneAt(
  lanes: readonly Lane[],
  rowHeight: number,
  scroll: number,
  cssY: number,
): number {
  if (cssY < AXIS) {
    return -1;
  }
  const { tops } = laneTops(lanes, rowHeight);
  const y = cssY + scroll;
  return lanes.findIndex((lane, index) => {
    const top = tops[index] ?? 0;
    return y >= top && y < top + Math.max(1, lane.rows.length) * rowHeight;
  });
}

export interface TimelineFrame {
  width: number;
  height: number;
  dpr: number;
  lanes: readonly Lane[];
  view: View;
  rowHeight: number;
  /** Vertical scroll of the lanes, in CSS pixels. */
  scroll: number;
  colors: ChartColors;
  /** A selected time range to shade, such as a brush that filters linked views. */
  selection?: View | null | undefined;
  brush?: readonly [number, number] | null | undefined;
  hover?: { lane: number; span: number } | null | undefined;
}

/** Each lane's top in CSS content pixels, below the axis, plus the total height. */
export function laneTops(
  lanes: readonly Lane[],
  rowHeight: number,
): { tops: number[]; height: number } {
  const tops: number[] = [];
  let y = AXIS;
  for (const lane of lanes) {
    tops.push(y);
    y += Math.max(1, lane.rows.length) * rowHeight + 1;
  }
  return { tops, height: y };
}

const MERGE = 2;

export function drawTimeline(ctx: CanvasRenderingContext2D, frame: TimelineFrame): void {
  const { dpr, colors, view } = frame;
  const gutter = Math.round(gutterFor(frame.width / dpr) * dpr);
  const axis = Math.round(AXIS * dpr);
  const width = Math.max(1, frame.width - gutter);
  const scale = width / (view.x1 - view.x0);
  const rowH = Math.round(frame.rowHeight * dpr);
  const gap = hairline(dpr);
  const { tops } = laneTops(frame.lanes, frame.rowHeight);

  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.fillStyle = colors.surface;
  ctx.fillRect(0, 0, frame.width, frame.height);
  ctx.font = `${Math.round(11 * dpr)}px ${colors.font}`;
  ctx.textBaseline = "middle";

  ctx.save();
  ctx.beginPath();
  ctx.rect(0, axis, frame.width, frame.height - axis);
  ctx.clip();
  for (const [index, lane] of frame.lanes.entries()) {
    const top = Math.round(((tops[index] ?? 0) - frame.scroll) * dpr);
    const laneH = Math.max(1, lane.rows.length) * rowH;
    if (top + laneH < axis || top > frame.height) {
      continue;
    }
    ctx.fillStyle = colors.grid;
    ctx.fillRect(0, top + laneH, frame.width, gap);
    ctx.fillStyle = colors.ink;
    ctx.textAlign = "left";
    const label = fitLabel(ctx, lane.label, gutter - Math.round(10 * dpr));
    ctx.fillText(label, Math.round(6 * dpr), top + rowH / 2);

    for (const [depth, row] of lane.rows.entries()) {
      drawRow(ctx, frame, lane, row, { y: top + depth * rowH, gutter, width, scale, rowH, gap });
    }
    if (frame.hover?.lane === index) {
      const span = frame.hover.span;
      const depth = lane.rows.findIndex((row) => row.includes(span));
      const left = gutter + Math.max(0, ((lane.start[span] ?? 0) - view.x0) * scale);
      const right = gutter + Math.min(width, ((lane.end[span] ?? 0) - view.x0) * scale);
      const line = hairline(dpr);
      ctx.strokeStyle = colors.ink;
      ctx.lineWidth = line;
      ctx.strokeRect(
        snap(left, line),
        snap(top + depth * rowH + gap, line),
        Math.max(1, Math.round(right - left) - line),
        rowH - gap * 2 - line,
      );
    }
  }

  const shade = (from: number, to: number) => {
    const a = Math.max(gutter, Math.round(from));
    const b = Math.min(frame.width, Math.round(to));
    if (b > a) {
      ctx.globalAlpha = 0.15;
      ctx.fillStyle = colors.accent;
      ctx.fillRect(a, axis, b - a, frame.height - axis);
      ctx.globalAlpha = 1;
      ctx.fillStyle = colors.accent;
      ctx.fillRect(a, axis, hairline(dpr), frame.height - axis);
      ctx.fillRect(b - hairline(dpr), axis, hairline(dpr), frame.height - axis);
    }
  };
  if (frame.selection) {
    shade(
      gutter + (frame.selection.x0 - view.x0) * scale,
      gutter + (frame.selection.x1 - view.x0) * scale,
    );
  }
  if (frame.brush) {
    const [a, b] = frame.brush;
    shade(Math.min(a, b) * dpr, Math.max(a, b) * dpr);
  }
  ctx.restore();

  // The time axis stays on top while lanes scroll under it.
  ctx.fillStyle = colors.surface;
  ctx.fillRect(0, 0, frame.width, axis);
  ctx.fillStyle = colors.grid;
  ctx.fillRect(0, axis - gap, frame.width, gap);
  ctx.fillRect(gutter - gap, 0, gap, frame.height);
  const target = Math.max(2, Math.floor(width / dpr / 100));
  const step = timeStep(view.x1 - view.x0, target);
  ctx.fillStyle = colors.axis;
  ctx.textAlign = "center";
  for (const tick of timeTicks(view.x0, view.x1, target)) {
    const x = snap(gutter + (tick - view.x0) * scale, 1);
    ctx.fillRect(Math.floor(x), axis - Math.round(4 * dpr), gap, Math.round(4 * dpr));
    const label = formatTime(tick, step);
    const half = ctx.measureText(label).width / 2;
    if (x - half >= gutter && x + half <= frame.width) {
      ctx.fillText(label, x, axis / 2);
    }
  }
}

/** The span under a CSS point, or null. */
export function hitTimeline(
  lanes: readonly Lane[],
  view: View,
  cssWidth: number,
  rowHeight: number,
  scroll: number,
  cssX: number,
  cssY: number,
): { lane: number; span: number } | null {
  const gutter = gutterFor(cssWidth);
  if (cssX < gutter || cssY < AXIS) {
    return null;
  }
  const { tops } = laneTops(lanes, rowHeight);
  const y = cssY + scroll;
  const x = view.x0 + ((cssX - gutter) / Math.max(1, cssWidth - gutter)) * (view.x1 - view.x0);
  for (const [index, lane] of lanes.entries()) {
    const top = tops[index] ?? 0;
    const depth = Math.floor((y - top) / rowHeight);
    if (depth < 0 || depth >= Math.max(1, lane.rows.length)) {
      continue;
    }
    const row = lane.rows[depth];
    if (!row) {
      return null;
    }
    // Thin spans are hard to hit; accept a pointer within 2px of one.
    const slack = (2 / Math.max(1, cssWidth - gutter)) * (view.x1 - view.x0);
    const at = row[firstEndingAfter(lane, row, x - slack)];
    return at !== undefined && (lane.start[at] ?? 0) <= x + slack
      ? { lane: index, span: at }
      : null;
  }
  return null;
}

interface RowBox {
  y: number;
  gutter: number;
  width: number;
  scale: number;
  rowH: number;
  gap: number;
}

/** Draws one row of a lane. Spans thinner than two device pixels merge into muted blocks. */
function drawRow(
  ctx: CanvasRenderingContext2D,
  frame: TimelineFrame,
  lane: Lane,
  row: Int32Array,
  box: RowBox,
): void {
  const { colors, view, dpr } = frame;
  const { y, gutter, width, scale, rowH, gap } = box;
  let runFrom = -1;
  let runTo = -1;
  const flushRun = () => {
    if (runTo > runFrom) {
      ctx.globalAlpha = 0.45;
      ctx.fillStyle = colors.muted;
      ctx.fillRect(runFrom, y + gap, Math.max(1, runTo - runFrom), rowH - gap * 2);
      ctx.globalAlpha = 1;
    }
    runFrom = -1;
    runTo = -1;
  };
  for (let at = firstEndingAfter(lane, row, view.x0); at < row.length; at += 1) {
    const span = row[at] ?? 0;
    const start = lane.start[span] ?? 0;
    if (start >= view.x1) {
      break;
    }
    const left = gutter + Math.max(0, (start - view.x0) * scale);
    const right = gutter + Math.min(width, ((lane.end[span] ?? 0) - view.x0) * scale);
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
    const w = Math.round(right) - x;
    ctx.fillStyle = colors.series[(lane.kind[span] ?? 1) - 1] ?? colors.muted;
    ctx.fillRect(x, y + gap, w, rowH - gap * 2);
    const name = lane.names[lane.name[span] ?? 0] ?? "";
    if (w > 30 * dpr && name !== "") {
      ctx.fillStyle = colors.surface;
      ctx.textAlign = "left";
      ctx.fillText(name, x + Math.round(4 * dpr), y + rowH / 2, w - Math.round(8 * dpr));
    }
  }
  flushRun();
}
