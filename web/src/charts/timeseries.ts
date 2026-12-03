import { hairline, snap } from "./canvas";
import { type Decimated, decimate, lowerBound } from "./decimate";
import {
  formatNumber,
  formatTime,
  niceDomain,
  niceStep,
  niceTicks,
  timeStep,
  timeTicks,
} from "./scale";
import type { ChartColors } from "./theme";

export type SeriesKind = "line" | "step" | "area";

/** One line. xs are sorted ascending; a NaN y is a gap in the data. */
export interface Series {
  id: string;
  label: string;
  xs: ArrayLike<number>;
  ys: ArrayLike<number>;
  kind?: SeriesKind;
  /** Categorical color 1 to 8; defaults to the series' position. */
  color?: number;
}

export interface View {
  x0: number;
  x1: number;
}

export type XAxis = "time" | "number";

/** Space for the axis labels, in CSS pixels. The left gutter grows to fit wide y labels. */
export const MARGIN = { left: 44, right: 8, top: 8, bottom: 20 } as const;

/** Where the plot area sits, in device pixels, and the value range it shows. */
export interface Plot {
  dpr: number;
  left: number;
  top: number;
  width: number;
  height: number;
  x0: number;
  x1: number;
  y0: number;
  y1: number;
}

export interface Frame {
  /** Canvas size in device pixels. */
  width: number;
  height: number;
  dpr: number;
  view: View;
  series: readonly Series[];
  colors: ChartColors;
  xAxis: XAxis;
  /** Keep this value in the y range, such as 0 for CPU percent. */
  yMin?: number | undefined;
  formatY?: ((value: number) => string) | undefined;
  /** A brush selection in progress, as two CSS x positions inside the canvas. */
  brush?: readonly [number, number] | null | undefined;
  /** The crosshair's x value. */
  cursor?: number | null | undefined;
  /** Spans to shade behind the lines, such as windows whose data is missing. */
  bands?: readonly View[] | undefined;
}

/** The x range covered by all series, or null when there is no data. */
export function extentOf(series: readonly Series[]): View | null {
  let x0 = Number.POSITIVE_INFINITY;
  let x1 = Number.NEGATIVE_INFINITY;
  for (const each of series) {
    const end = each.xs.length - 1;
    if (end >= 0) {
      x0 = Math.min(x0, each.xs[0] ?? x0);
      x1 = Math.max(x1, each.xs[end] ?? x1);
    }
  }
  return x1 >= x0 ? { x0, x1: x1 > x0 ? x1 : x0 + 1 } : null;
}

/** Converts a CSS x position on the canvas to a data x value. */
export function valueAt(plot: Plot, cssX: number): number {
  return plot.x0 + ((cssX * plot.dpr - plot.left) / plot.width) * (plot.x1 - plot.x0);
}

/** Converts a data x value to a CSS x position on the canvas. */
export function positionOf(plot: Plot, x: number): number {
  return (plot.left + ((x - plot.x0) / (plot.x1 - plot.x0)) * plot.width) / plot.dpr;
}

/** The index of the point nearest x, or -1 for an empty series. */
export function nearest(xs: ArrayLike<number>, x: number): number {
  if (xs.length === 0) {
    return -1;
  }
  const at = lowerBound(xs, x);
  if (at === 0) {
    return 0;
  }
  if (at >= xs.length) {
    return xs.length - 1;
  }
  return x - (xs[at - 1] ?? 0) <= (xs[at] ?? 0) - x ? at - 1 : at;
}

export function formatX(axis: XAxis, x: number, step: number): string {
  return axis === "time" ? formatTime(x, step) : formatNumber(x);
}

/** The tick step the x axis uses for this span and width, so readouts match the axis. */
export function xStep(axis: XAxis, span: number, cssWidth: number): number {
  const target = Math.max(2, Math.floor(cssWidth / 90));
  return axis === "time" ? timeStep(span, target) : niceStep(span, target);
}

/**
 * How many y labels to aim for: one per 40 CSS px of plot, but no more than 8, so a tall pane
 * reads as a few round values rather than a ruler.
 */
export function yTarget(cssHeight: number): number {
  return Math.min(8, Math.max(2, Math.floor(cssHeight / 40)));
}

/** Draws a time series chart and returns where its plot area ended up. */
export function drawTimeSeries(ctx: CanvasRenderingContext2D, frame: Frame): Plot {
  const { dpr, colors } = frame;
  const top = Math.round(MARGIN.top * dpr);
  const height = Math.max(1, frame.height - top - Math.round(MARGIN.bottom * dpr));
  const { x0, x1 } = frame.view;

  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.fillStyle = colors.surface;
  ctx.fillRect(0, 0, frame.width, frame.height);

  // Decimate first: the visible envelope is exact at any width, so it also gives the y range.
  const right = Math.round(MARGIN.right * dpr);
  const least = Math.round(MARGIN.left * dpr);
  const shapeAt = (columns: number) =>
    frame.series.map((series) => decimate(series.xs, series.ys, x0, x1, columns));
  let shapes = shapeAt(Math.max(1, frame.width - least - right));
  let lo = Number.POSITIVE_INFINITY;
  let hi = Number.NEGATIVE_INFINITY;
  for (const shape of shapes) {
    for (let at = 0; at < shape.length; at += 1) {
      const y = shape.ys[at] ?? Number.NaN;
      if (!Number.isNaN(y)) {
        lo = Math.min(lo, y);
        hi = Math.max(hi, y);
      }
    }
  }
  if (frame.yMin !== undefined) {
    lo = Math.min(lo, frame.yMin);
    hi = Math.max(hi, frame.yMin);
  }
  const target = yTarget(height / dpr);
  const [y0, y1] = niceDomain(lo, hi, target);
  const formatY = frame.formatY ?? formatNumber;
  ctx.font = `${Math.round(11 * dpr)}px ${colors.font}`;
  const yLabels = niceTicks(y0, y1, target).map((tick) => ({ tick, label: formatY(tick) }));
  // The gutter grows to fit the widest label, so a label such as "0.5 cores" is never cut.
  const widest = Math.max(0, ...yLabels.map((each) => ctx.measureText(each.label).width));
  const left = Math.max(least, Math.ceil(widest) + Math.round(10 * dpr));
  const width = Math.max(1, frame.width - left - right);
  if (left !== least) {
    // Decimated points are pixel columns, so a narrower plot needs its own.
    shapes = shapeAt(width);
  }
  const plot: Plot = { dpr, left, top, width, height, x0, x1, y0, y1 };

  const line = hairline(dpr);
  const toX = (x: number) => left + ((x - x0) / (x1 - x0)) * width;
  const toY = (y: number) => top + (1 - (y - y0) / (y1 - y0)) * height;

  // Grid and labels.
  ctx.lineWidth = 1;
  ctx.strokeStyle = colors.grid;
  ctx.fillStyle = colors.axis;
  ctx.beginPath();
  ctx.textAlign = "right";
  ctx.textBaseline = "middle";
  for (const { tick, label } of yLabels) {
    const y = snap(toY(tick), 1);
    ctx.moveTo(left, y);
    ctx.lineTo(left + width, y);
    ctx.fillText(label, left - Math.round(6 * dpr), y);
  }
  const step = xStep(frame.xAxis, x1 - x0, width / dpr);
  const xTicks =
    frame.xAxis === "time"
      ? timeTicks(x0, x1, Math.max(2, Math.floor(width / dpr / 90)))
      : niceTicks(x0, x1, Math.max(2, Math.floor(width / dpr / 90)));
  ctx.textAlign = "center";
  ctx.textBaseline = "top";
  for (const tick of xTicks) {
    const x = snap(toX(tick), 1);
    ctx.moveTo(x, top);
    ctx.lineTo(x, top + height);
    const label = formatX(frame.xAxis, tick, step);
    const half = ctx.measureText(label).width / 2;
    // Leave out labels that would be cut off at the canvas edges.
    if (x - half >= 0 && x + half <= frame.width) {
      ctx.fillText(label, x, top + height + Math.round(5 * dpr));
    }
  }
  ctx.stroke();

  ctx.save();
  ctx.beginPath();
  ctx.rect(left, top, width, height);
  ctx.clip();

  if (frame.bands && frame.bands.length > 0) {
    ctx.globalAlpha = 0.14;
    ctx.fillStyle = colors.muted;
    for (const band of frame.bands) {
      const from = Math.max(left, Math.floor(toX(band.x0)));
      const to = Math.min(left + width, Math.ceil(toX(band.x1)));
      if (to > from) {
        ctx.fillRect(from, top, to - from, height);
      }
    }
    ctx.globalAlpha = 1;
  }

  // Series. Coordinates snap to whole pixels so flat and vertical runs stay one line wide.
  ctx.lineWidth = line;
  ctx.lineJoin = "miter";
  ctx.lineCap = "butt";
  const baseline = snap(toY(Math.max(y0, Math.min(y1, frame.yMin ?? y0))), line);
  for (const [index, series] of frame.series.entries()) {
    const shape = shapes[index];
    if (!shape) {
      continue;
    }
    const color =
      colors.series[((series.color ?? index + 1) - 1) % colors.series.length] ?? colors.ink;
    const kind = series.kind ?? "line";
    if (shape.merged) {
      drawDense(ctx, shape, { left, line, toY, color, area: kind === "area", baseline });
    } else {
      drawSparse(ctx, shape, { line, toX, toY, color, kind, baseline });
    }
  }

  if (frame.brush) {
    const [a, b] = frame.brush;
    const from = Math.max(left, Math.round(Math.min(a, b) * dpr));
    const to = Math.min(left + width, Math.round(Math.max(a, b) * dpr));
    ctx.globalAlpha = 0.15;
    ctx.fillStyle = colors.accent;
    ctx.fillRect(from, top, to - from, height);
    ctx.globalAlpha = 1;
    ctx.strokeStyle = colors.accent;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(snap(from, 1), top);
    ctx.lineTo(snap(from, 1), top + height);
    ctx.moveTo(snap(to, 1), top);
    ctx.lineTo(snap(to, 1), top + height);
    ctx.stroke();
  }

  if (
    frame.cursor !== null &&
    frame.cursor !== undefined &&
    frame.cursor >= x0 &&
    frame.cursor <= x1
  ) {
    const x = snap(toX(frame.cursor), 1);
    ctx.strokeStyle = colors.muted;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(x, top);
    ctx.lineTo(x, top + height);
    ctx.stroke();
  }
  ctx.restore();
  return plot;
}

interface Pen {
  line: number;
  toY: (y: number) => number;
  color: string;
  baseline: number;
}

/**
 * Draws a series with a few points per pixel column as one filled bar per column: the column's
 * exact min to max, stretched to meet the previous column's last value. That is the same set of
 * pixels a min-max line covers, without rasterizing thousands of tiny joined segments.
 */
function drawDense(
  ctx: CanvasRenderingContext2D,
  shape: Decimated,
  pen: Pen & { left: number; area: boolean },
): void {
  const { line, toY } = pen;
  const half = Math.floor((line - 1) / 2);
  const columns: number[] = [];
  const highs: number[] = [];
  const lows: number[] = [];
  // True where a column starts again after a gap, so the area fill breaks there too.
  const fresh: boolean[] = [];
  const bridges: number[] = [];
  let previousColumn = Number.NaN;
  let previousLast = Number.NaN;
  let at = 0;
  while (at < shape.length) {
    const column = shape.xs[at] ?? 0;
    const first = shape.ys[at] ?? Number.NaN;
    if (Number.isNaN(first)) {
      previousLast = Number.NaN;
      at += 1;
      continue;
    }
    let lo = first;
    let hi = first;
    let next = at + 1;
    while (
      next < shape.length &&
      shape.xs[next] === column &&
      !Number.isNaN(shape.ys[next] ?? Number.NaN)
    ) {
      const y = shape.ys[next] ?? first;
      lo = Math.min(lo, y);
      hi = Math.max(hi, y);
      next += 1;
    }
    const last = shape.ys[next - 1] ?? first;
    if (!Number.isNaN(previousLast)) {
      if (column - previousColumn <= 1) {
        lo = Math.min(lo, previousLast);
        hi = Math.max(hi, previousLast);
      } else {
        // Columns with no points between them: join with a plain segment.
        bridges.push(previousColumn, previousLast, column, first);
      }
    }
    fresh.push(Number.isNaN(previousLast));
    columns.push(column);
    highs.push(hi);
    lows.push(lo);
    previousColumn = column;
    previousLast = last;
    at = next;
  }

  ctx.fillStyle = pen.color;
  if (pen.area) {
    // One polygon over the column tops, filled once; a bar per column would be thousands of ops.
    ctx.globalAlpha = 0.18;
    ctx.beginPath();
    let open = false;
    let previous = Number.NaN;
    for (const [index, column] of columns.entries()) {
      const x = pen.left + column;
      const top = Math.floor(toY(highs[index] ?? 0));
      if (!open || column - previous > 1 || fresh[index]) {
        if (open) {
          ctx.lineTo(pen.left + previous + 1, pen.baseline);
        }
        ctx.moveTo(x, pen.baseline);
        open = true;
      }
      ctx.lineTo(x, top);
      ctx.lineTo(x + 1, top);
      previous = column;
    }
    if (open) {
      ctx.lineTo(pen.left + previous + 1, pen.baseline);
    }
    ctx.fill();
    ctx.globalAlpha = 1;
  }
  for (const [index, column] of columns.entries()) {
    const top = Math.floor(toY(highs[index] ?? 0)) - half;
    const bottom = Math.floor(toY(lows[index] ?? 0)) - half + line;
    ctx.fillRect(pen.left + column - half, top, line, bottom - top);
  }
  if (bridges.length > 0) {
    ctx.strokeStyle = pen.color;
    ctx.beginPath();
    for (let index = 0; index < bridges.length; index += 4) {
      ctx.moveTo(
        snap(pen.left + (bridges[index] ?? 0), line),
        snap(toY(bridges[index + 1] ?? 0), line),
      );
      ctx.lineTo(
        snap(pen.left + (bridges[index + 2] ?? 0), line),
        snap(toY(bridges[index + 3] ?? 0), line),
      );
    }
    ctx.stroke();
  }
}

/** Draws a series with room between points as straight or stepped segments. */
function drawSparse(
  ctx: CanvasRenderingContext2D,
  shape: Decimated,
  pen: Pen & { toX: (x: number) => number; kind: SeriesKind },
): void {
  const { line } = pen;
  const runs: number[][] = [];
  let run: number[] = [];
  let previousY = Number.NaN;
  for (let at = 0; at < shape.length; at += 1) {
    const raw = shape.ys[at] ?? Number.NaN;
    if (Number.isNaN(raw)) {
      if (run.length > 0) {
        runs.push(run);
      }
      run = [];
      previousY = Number.NaN;
      continue;
    }
    const x = snap(pen.toX(shape.xs[at] ?? 0), line);
    const y = snap(pen.toY(raw), line);
    if (pen.kind === "step" && !Number.isNaN(previousY)) {
      run.push(x, previousY);
    }
    run.push(x, y);
    previousY = y;
  }
  if (run.length > 0) {
    runs.push(run);
  }

  if (pen.kind === "area") {
    ctx.globalAlpha = 0.18;
    ctx.fillStyle = pen.color;
    for (const points of runs) {
      ctx.beginPath();
      ctx.moveTo(points[0] ?? 0, pen.baseline);
      for (let at = 0; at < points.length; at += 2) {
        ctx.lineTo(points[at] ?? 0, points[at + 1] ?? 0);
      }
      ctx.lineTo(points.at(-2) ?? 0, pen.baseline);
      ctx.closePath();
      ctx.fill();
    }
    ctx.globalAlpha = 1;
  }
  ctx.strokeStyle = pen.color;
  ctx.beginPath();
  for (const points of runs) {
    ctx.moveTo(points[0] ?? 0, points[1] ?? 0);
    if (points.length === 2) {
      // A lone point between gaps still shows, as a short tick.
      ctx.lineTo((points[0] ?? 0) + line, points[1] ?? 0);
    }
    for (let at = 2; at < points.length; at += 2) {
      ctx.lineTo(points[at] ?? 0, points[at + 1] ?? 0);
    }
  }
  ctx.stroke();
}
