import { hairline } from "./canvas";
import { formatTime, timeStep, timeTicks } from "./scale";
import type { ChartColors } from "./theme";

/**
 * A grid of values over time: rows are latency buckets or machines, columns are time buckets.
 * values[row * cols + col]; NaN is no data.
 */
export interface HeatGrid {
  rows: number;
  cols: number;
  values: Float64Array;
  rowLabels: readonly string[];
  /** Time of column 0's left edge and the width of one column, in epoch ms. */
  x0: number;
  step: number;
}

/** The label gutter and time axis, in CSS pixels. */
export const HEAT_GUTTER = 96;
export const HEAT_AXIS = 20;

export interface HeatFrame {
  width: number;
  height: number;
  dpr: number;
  grid: HeatGrid;
  colors: ChartColors;
  /** Log scale keeps a few hot cells from washing out the rest, as latency needs. */
  log: boolean;
  hover?: { row: number; col: number } | null | undefined;
}

/** Maps a value to a step 0..steps-1 of the ramp, or -1 for no data or zero. */
export function rampIndex(value: number, max: number, steps: number, log: boolean): number {
  if (!(value > 0) || !(max > 0)) {
    return -1;
  }
  const share = log ? Math.log1p(value) / Math.log1p(max) : value / max;
  return Math.min(steps - 1, Math.max(0, Math.floor(share * steps - 1e-9)));
}

const parse = (color: string): [number, number, number] => {
  const [r = 0, g = 0, b = 0] = (color.match(/\d+(\.\d+)?/gu) ?? []).map(Number);
  return [r, g, b];
};

let scratch: {
  canvas: OffscreenCanvas | HTMLCanvasElement;
  ctx: OffscreenCanvasRenderingContext2D | CanvasRenderingContext2D;
} | null = null;

function cells(cols: number, rows: number) {
  if (!scratch) {
    const canvas =
      typeof OffscreenCanvas === "function"
        ? new OffscreenCanvas(1, 1)
        : document.createElement("canvas");
    const ctx = canvas.getContext("2d") as
      | OffscreenCanvasRenderingContext2D
      | CanvasRenderingContext2D
      | null;
    if (!ctx) {
      return null;
    }
    scratch = { canvas, ctx };
  }
  if (scratch.canvas.width !== cols || scratch.canvas.height !== rows) {
    scratch.canvas.width = cols;
    scratch.canvas.height = rows;
  }
  return scratch;
}

export function drawHeatmap(ctx: CanvasRenderingContext2D, frame: HeatFrame): void {
  const { dpr, colors, grid } = frame;
  const gutter = Math.round(HEAT_GUTTER * dpr);
  const axis = Math.round(HEAT_AXIS * dpr);
  const width = Math.max(1, frame.width - gutter);
  const height = Math.max(1, frame.height - axis);

  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.fillStyle = colors.surface;
  ctx.fillRect(0, 0, frame.width, frame.height);

  let max = 0;
  for (const value of grid.values) {
    if (value > max) {
      max = value;
    }
  }
  const ramp = colors.heat.map(parse);
  const empty = parse(colors.grid);
  const scratchpad = cells(Math.max(1, grid.cols), Math.max(1, grid.rows));
  if (scratchpad && grid.rows > 0 && grid.cols > 0) {
    const image = scratchpad.ctx.createImageData(grid.cols, grid.rows);
    for (let row = 0; row < grid.rows; row += 1) {
      for (let col = 0; col < grid.cols; col += 1) {
        const step = rampIndex(
          grid.values[row * grid.cols + col] ?? Number.NaN,
          max,
          ramp.length,
          frame.log,
        );
        const [r, g, b] = step < 0 ? empty : (ramp[step] ?? empty);
        const at = (row * grid.cols + col) * 4;
        image.data[at] = r;
        image.data[at + 1] = g;
        image.data[at + 2] = b;
        image.data[at + 3] = 255;
      }
    }
    scratchpad.ctx.putImageData(image, 0, 0);
    // Nearest neighbor keeps every cell a hard-edged block instead of a blur.
    ctx.imageSmoothingEnabled = false;
    ctx.drawImage(scratchpad.canvas, gutter, 0, width, height);
  }

  // Row labels, skipping rows too short to fit text.
  ctx.font = `${Math.round(11 * dpr)}px ${colors.font}`;
  ctx.fillStyle = colors.ink;
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  const rowH = height / Math.max(1, grid.rows);
  const every = Math.max(1, Math.ceil((14 * dpr) / rowH));
  for (let row = 0; row < grid.rows; row += every) {
    ctx.fillText(
      grid.rowLabels[row] ?? "",
      Math.round(6 * dpr),
      (row + 0.5) * rowH,
      gutter - Math.round(10 * dpr),
    );
  }

  if (frame.hover) {
    const line = hairline(dpr);
    const colW = width / Math.max(1, grid.cols);
    ctx.strokeStyle = colors.ink;
    ctx.lineWidth = line;
    ctx.strokeRect(
      Math.round(gutter + frame.hover.col * colW) + line / 2,
      Math.round(frame.hover.row * rowH) + line / 2,
      Math.max(1, Math.round(colW) - line),
      Math.max(1, Math.round(rowH) - line),
    );
  }

  const x1 = grid.x0 + grid.cols * grid.step;
  if (!(x1 > grid.x0)) {
    return;
  }
  const target = Math.max(2, Math.floor(width / dpr / 100));
  const tick = timeStep(x1 - grid.x0, target);
  ctx.fillStyle = colors.axis;
  ctx.textAlign = "center";
  for (const at of timeTicks(grid.x0, x1, target)) {
    const x = gutter + ((at - grid.x0) / (x1 - grid.x0)) * width;
    const label = formatTime(at, tick);
    const half = ctx.measureText(label).width / 2;
    if (x - half >= gutter && x + half <= frame.width) {
      ctx.fillText(label, x, height + axis / 2);
    }
  }
}

/** The cell under a CSS point, or null. */
export function hitHeatmap(
  grid: HeatGrid,
  cssWidth: number,
  cssHeight: number,
  x: number,
  y: number,
) {
  const width = cssWidth - HEAT_GUTTER;
  const height = cssHeight - HEAT_AXIS;
  if (
    grid.rows <= 0 ||
    grid.cols <= 0 ||
    x < HEAT_GUTTER ||
    y < 0 ||
    x >= cssWidth ||
    y >= height ||
    width <= 0
  ) {
    return null;
  }
  return {
    row: Math.min(grid.rows - 1, Math.floor((y / height) * grid.rows)),
    col: Math.min(grid.cols - 1, Math.floor(((x - HEAT_GUTTER) / width) * grid.cols)),
  };
}
