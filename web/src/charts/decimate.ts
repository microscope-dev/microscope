/**
 * Min-max decimation for line charts. Points in the visible window are bucketed by pixel
 * column, and each column keeps its first, lowest, highest, and last point in x order. A
 * column's on-screen envelope is exactly its min and max, so no spike can vanish however many
 * points share a pixel. NaN y values are gaps; they survive so the line breaks there.
 *
 * LTTB is deliberately not used: it picks points by triangle area and can drop a one-sample
 * spike, which is the exact thing profilers need to see.
 */

export interface Decimated {
  /** Pixel column of each kept point, or the raw x when nothing was merged. */
  xs: Float64Array;
  ys: Float64Array;
  indices: Uint32Array;
  length: number;
  /** True when points were merged into columns; xs then hold column indexes. */
  merged: boolean;
}

/** First index whose x is >= value, in sorted xs. */
export function lowerBound(xs: ArrayLike<number>, value: number, from = 0, to = xs.length): number {
  let lo = from;
  let hi = to;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if ((xs[mid] ?? 0) < value) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

/** First index whose x is > value, in sorted xs. */
export function upperBound(xs: ArrayLike<number>, value: number, from = 0, to = xs.length): number {
  let lo = from;
  let hi = to;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if ((xs[mid] ?? 0) <= value) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

/**
 * The points to draw for x in [x0, x1] across `columns` pixel columns, plus one point on each
 * side so the line runs off the edges. xs must be sorted ascending.
 */
export function decimate(
  xs: ArrayLike<number>,
  ys: ArrayLike<number>,
  x0: number,
  x1: number,
  columns: number,
): Decimated {
  const start = Math.max(0, lowerBound(xs, x0) - 1);
  const end = Math.min(xs.length, upperBound(xs, x1) + 1);
  const count = end - start;
  const width = Math.max(1, Math.floor(columns));

  // Merge once there is more than one point per two columns; below that, lines are cheap.
  if (count * 2 <= width || x1 <= x0) {
    const outX = new Float64Array(Math.max(0, count));
    const outY = new Float64Array(Math.max(0, count));
    const indices = new Uint32Array(outX.length);
    for (let at = 0; at < count; at += 1) {
      indices[at] = start + at;
      outX[at] = xs[start + at] ?? 0;
      outY[at] = ys[start + at] ?? Number.NaN;
    }
    return { xs: outX, ys: outY, indices, length: Math.max(0, count), merged: false };
  }

  // Usually at most four points per column. Gaps can add more, so the buffers grow on demand
  // instead of dropping points past the end.
  let outX = new Float64Array(width * 6 + 8);
  let outY = new Float64Array(width * 6 + 8);
  let indices = new Uint32Array(outX.length);
  let length = 0;
  const push = (column: number, index: number) => {
    if (length === outX.length) {
      const grownX = new Float64Array(outX.length * 2);
      const grownY = new Float64Array(outY.length * 2);
      grownX.set(outX);
      grownY.set(outY);
      outX = grownX;
      outY = grownY;
      const grown = new Uint32Array(outX.length);
      grown.set(indices);
      indices = grown;
    }
    outX[length] = column;
    outY[length] = ys[index] ?? Number.NaN;
    indices[length] = index;
    length += 1;
  };

  const scale = width / (x1 - x0);
  let column = Number.NaN;
  let first = 0;
  let last = 0;
  let min = 0;
  let max = 0;
  let minY = 0;
  let maxY = 0;
  let open = false;

  const flush = () => {
    if (!open) {
      return;
    }
    // Emit the column's points in x order without repeats: first, then min and max in the
    // order they occurred, then last.
    push(column, first);
    const early = Math.min(min, max);
    const late = Math.max(min, max);
    if (early !== first) {
      push(column, early);
    }
    if (late !== early && late !== first) {
      push(column, late);
    }
    if (last !== late && last !== early && last !== first) {
      push(column, last);
    }
    open = false;
  };

  for (let index = start; index < end; index += 1) {
    const x = xs[index] ?? 0;
    const y = ys[index] ?? Number.NaN;
    // Points just outside the window land in the column beyond each edge.
    const at = Math.min(width, Math.max(-1, Math.floor((x - x0) * scale)));
    if (Number.isNaN(y)) {
      flush();
      // One marker per gap: a long run of missing samples breaks the line once.
      if (length === 0 || !Number.isNaN(outY[length - 1] ?? 0)) {
        push(at, index);
      }
      column = Number.NaN;
      continue;
    }
    if (!open || at !== column) {
      flush();
      column = at;
      first = index;
      last = index;
      min = index;
      max = index;
      minY = y;
      maxY = y;
      open = true;
      continue;
    }
    last = index;
    if (y < minY) {
      min = index;
      minY = y;
    }
    if (y > maxY) {
      max = index;
      maxY = y;
    }
  }
  flush();
  return { xs: outX, ys: outY, indices, length, merged: true };
}
