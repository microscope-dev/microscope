// microscope: {"id":"team/line@1","projection":"line","options":{}}
const nanos = (unit) => unit === "ns" || unit === "nanoseconds";

function format(value, unit = "", resolution = Infinity) {
  const magnitude = Math.abs(value);
  const scales = nanos(unit)
    ? [
        [1e9, "s"],
        [1e6, "ms"],
        [1e3, "µs"],
        [1, "ns"],
      ]
    : unit === "bytes" || unit === "B"
      ? [
          [2 ** 30, "GiB"],
          [2 ** 20, "MiB"],
          [1024, "KiB"],
          [1, "B"],
        ]
      : [];
  const [scale, suffix] = scales.find(([size]) => magnitude >= size) ?? scales.at(-1) ?? [1, unit];
  const n = value / scale;
  const [k, prefix] =
    Math.abs(n) >= 1e9
      ? [1e9, "B"]
      : Math.abs(n) >= 1e6
        ? [1e6, "M"]
        : Math.abs(n) >= 1e4
          ? [1e3, "k"]
          : [1, ""];
  const digits = Math.max(4, Math.min(15, 2 + Math.ceil(Math.log10(magnitude / resolution))));
  return `${Number((n / k).toPrecision(digits))}${prefix}${suffix && suffix !== "%" ? " " : ""}${suffix.slice(0, 32)}`;
}

function step(target) {
  const base = 10 ** Math.floor(Math.log10(target));
  for (const n of [1, 2, 2.5, 5, 10]) if (n * base >= target) return n * base;
  return target;
}

function spacing(values) {
  let gap = Infinity;
  for (let i = 1; i < values.length; i++) {
    const delta = values[i] - values[i - 1];
    if (delta > 0) gap = Math.min(gap, delta);
  }
  return gap === Infinity ? 1 : gap;
}

function clock(instant, interval) {
  const ns = globalThis.microscope.wall(instant);
  const fraction = ((ns % 1000000000n) + 1000000000n) % 1000000000n;
  const iso = new Date(Number((ns - fraction) / 1000000n)).toISOString();
  if (interval >= 86400e9) return iso.slice(0, 10);
  if (interval >= 3600e9) return `${iso.slice(5, 10)} ${iso.slice(11, 16)}`;
  if (interval >= 60e9) return iso.slice(11, 16);
  const time = iso.slice(11, 19);
  if (interval >= 1e9) return time;
  const digits = interval >= 1e6 ? 3 : interval >= 1e3 ? 6 : 9;
  return `${time}.${String(fraction).padStart(9, "0").slice(0, digits)}`;
}

globalThis.microscope.draw((input, { width }) => {
  const { min: smaller, max: larger, floor } = Math;
  const { projection, rows, units, height, extent } = input;
  const heat = projection === "heatmap";
  const histogram = projection === "histogram";
  const lineChart = projection === "line";
  const axes = height >= 120 && width >= 180;
  const {
    ink,
    ink2 = ink,
    line = ink2,
    surface = "white",
    accent,
    heat: ramp = [accent],
    changed = accent,
  } = globalThis.microscope.theme;
  const shapes = [];
  const bands = [];
  const plot = { type: "visualization", width, height, shapes, bands };
  const rect = (x, y, w, h, fill, opacity = 1) =>
    shapes.push({ type: "rect", x, y, width: w, height: h, fill, opacity });
  const text = (x, y, label, anchor = "start") =>
    shapes.push({
      type: "text",
      x,
      y,
      text: label,
      anchor,
      baseline: "middle",
      size: 10,
      family: "mono",
      fill: ink2,
    });

  const values = rows.map((row) => (heat || histogram ? row.count : row.value));
  let min = Infinity;
  let max = -Infinity;
  let peak = 0;
  let total = 0;
  for (const [i, value] of values.entries()) {
    if (value === null) continue;
    min = smaller(min, value);
    if (value > max) {
      max = value;
      peak = i;
    }
    total += value;
  }

  // Times and bucket boundaries are the left edges of cells. Missing cells stay empty.
  const stride = histogram ? 1 : (input.stride ?? spacing(rows.map((row) => row.x)));
  const duration = extent + stride;
  const scale = nanos(units.time) ? 1 : 1e6;
  let origin;
  if (!histogram && rows.length > 0) {
    const { time, x } = rows[0];
    const start = /^-?\d{1,20}$/u.test(time)
      ? BigInt(time) * BigInt(scale)
      : BigInt(Math.round(Number(time) * scale));
    origin = start - BigInt(Math.round(x * scale));
    const end = origin + BigInt(Math.round(duration * scale));
    if (end > origin) plot.timeAxis = { fromNs: String(origin), toNs: String(end) };
  }
  if (min === Infinity) {
    plot.caption = rows.length > 0 ? "No values" : "No data";
    text(width / 2, height / 2, plot.caption, "middle");
    return plot;
  }

  const bins =
    heat || histogram ? [...new Set(rows.map((r) => r.bucket))].toSorted((a, b) => a - b) : [];
  const binSize = spacing(bins);
  const first = bins[0] ?? 0;
  const range = (bins.at(-1) ?? 0) - first + binSize;
  const top = axes ? (heat ? 27 : 17) : height * 0.08;
  const bottom = axes ? height - 25 : height * 0.92;
  // Bars always start at zero. For narrow line ranges, give small changes room to show.
  const focus = lineChart && max > min && max - min < Math.max(Math.abs(min), Math.abs(max)) / 2;
  const low = focus ? min : Math.min(min, 0);
  const high = focus ? max : Math.max(max, 0) || (low === 0 ? 1 : 0);
  const y = (value) => bottom - ((value - low) / (high - low)) * (bottom - top);
  const binY = (bucket) => Math.max(top, bottom - ((bucket - first) / range) * (bottom - top));
  const w = width * (histogram ? binSize / range : stride / duration);
  const x = (row) => width * (histogram ? (row.bucket - first) / range : row.x / duration);
  const count = (n) => format(n, units.count);
  const bucketLabel = (n) => format(n, units.bucket, binSize);
  const metric = (n) => format(n, units.value, high - low);
  const zone = axes && !histogram ? `, ${globalThis.microscope.zone(origin)}` : "";
  if (heat || histogram) {
    plot.caption = `${total} total, peak ${max} at ${bucketLabel(rows[peak].bucket)}${zone}`;
  } else {
    const last = values.at(-1);
    plot.caption = `Latest ${last === null ? "—" : metric(last)}, min ${metric(min)}, max ${metric(max)}${zone}`;
  }

  const labels = [];
  if (axes) {
    const tick = (at, label) => {
      const half = 3.2 * label.length + 2;
      const center = Math.max(half, Math.min(width - half, at));
      if (half * 2 > width || center - half < next) return;
      rect(Math.min(width - 1, Math.round(at)), bottom + 1, 1, 4, ink2, 0.55);
      text(center, height - 10, label, "middle");
      next = center + half + 10;
    };
    let next = 0;
    if (histogram) {
      const interval = step(range / Math.max(2, Math.floor(width / 68)));
      const start = Math.ceil(first / interval);
      for (let i = 0; i <= width / 68 + 2; i++) {
        const boundary = (start + i) * interval;
        if (boundary > first + range) break;
        tick(((boundary - first) / range) * width, bucketLabel(boundary));
      }
    } else {
      const span = duration * scale;
      const target = span / Math.max(2, Math.floor(width / 74));
      const interval = [
        1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 14400, 21600, 43200, 86400,
      ].find((s) => s * 1e9 >= target && target >= 1e9);
      const ns = interval ? interval * 1e9 : Math.max(1, Math.ceil(step(target)));
      const period = BigInt(ns);
      // Whole hours and days start on the clock people read, not on the one in UTC.
      const start = globalThis.microscope.wall(origin);
      const offset = Number((period - (start % period)) % period);
      // Ticks over an hour apart move when the clocks change, to stay on the same time of day.
      const hour = 3600e9;
      for (let passed = offset; passed <= span + (ns > hour ? hour : 0); passed += ns) {
        const at = origin + BigInt(Math.round(passed));
        const change =
          ns > hour ? Number(globalThis.microscope.wall(at) - at - (start - origin)) : 0;
        const delta = passed - change;
        if (delta <= span) tick((delta / span) * width, clock(at - BigInt(change), ns));
      }
    }

    const span = heat ? range : high - low;
    const target = span / Math.max(2, Math.min(7, Math.floor((bottom - top) / 32)));
    const interval = histogram && Number.isInteger(max) ? Math.max(1, step(target)) : step(target);
    const start = Math.ceil((heat ? first : low) / interval);
    for (let i = 0; i <= 7; i++) {
      const value = (start + i) * interval;
      if (value > (heat ? first + range : high)) break;
      const at = Math.round(heat ? binY(value) : y(value));
      const zero = !heat && value === 0;
      rect(0, at, width, 1, zero ? ink2 : line, zero ? 0.55 : 0.8);
      labels.push([at, heat ? bucketLabel(value) : histogram ? count(value) : metric(value)]);
    }
  } else if (!heat && low < 0 && high > 0) rect(0, Math.round(y(0)), width, 1, ink2, 0.5);

  const hit = (bandTop, end, left, right, i) => {
    const previous = bands.at(-1);
    const band =
      previous?.end === end
        ? previous
        : { top: Math.max(bandTop, previous?.end ?? 0), end, spans: [] };
    const start = larger(left, band.spans.at(-1)?.[1] ?? 0);
    if (start >= right || band.top >= end) return;
    if (band !== previous) bands.push(band);
    band.spans.push([start, right, i]);
  };
  if (heat) {
    const shade = (value) => ramp[Math.round((ramp.length - 1) * Math.sqrt(value / (max || 1)))];
    if (axes) {
      const label = count(max);
      const key = width - 8 - ramp.length * 11 - label.length * 6.4;
      if (key > 18) {
        text(key - 6, 10, "0", "end");
        for (const [i, fill] of ramp.entries()) rect(key + i * 11, 6, 10, 8, fill);
        text(width - 2, 10, label, "end");
        if (key > 110) text(key - 24, 10, "Count", "end");
      }
    }
    const order = rows.map((_, i) => i).toSorted((a, b) => rows[b].bucket - rows[a].bucket);
    for (const i of order) {
      if (values[i] === null) continue;
      const row = rows[i];
      const left = x(row);
      const start = binY(row.bucket + binSize);
      const end = binY(row.bucket);
      const h = end - start;
      rect(left, start, w - (w >= 5 ? 1 : 0), h - (h >= 5 ? 1 : 0), shade(values[i]));
      hit(start, end, left, Math.min(width, left + w), i);
    }
  } else if (lineChart) {
    let points = [];
    const flush = () => {
      if (points.length > 2)
        shapes.push({
          type: "polyline",
          points,
          stroke: accent,
          strokeWidth: axes ? 2 : 1.6,
          fill: "none",
        });
      points = [];
    };
    for (const [i, row] of rows.entries()) {
      if (row.value === null) {
        flush();
        continue;
      }
      const left = x(row);
      const center = left + w / 2;
      const at = y(row.value);
      points.push(center, at);
      const next = rows[i + 1];
      const last =
        !next || next.value === null || (next.x - row.x > 1.5 * stride && x(next) - left > 3);
      if (w >= 16 || (points.length === 2 && last) || i === rows.length - 1) {
        shapes.push({
          type: "circle",
          x: center,
          y: at,
          r: axes ? 3 : 2,
          fill: accent,
          select: `rows[${i}]`,
        });
      }
      // Decimation skips intermediate samples; keep the painted stroke hoverable.
      hit(0, height, left, Math.min(width, last ? left + w : x(next)), i);
      if (last) flush();
    }
  } else {
    const base = y(0);
    const gutter = Math.min(6, w * (histogram ? 0.08 : 0.18));
    // Keep both extrema in a dense column without painting thousands of translucent slivers.
    let column = -1;
    let positive;
    let negative;
    const paint = (left, size, value) => {
      if (value === undefined || value === 0) return;
      const h = Math.abs(y(value) - base);
      rect(left, value >= 0 ? base - h : base, size, h, value < 0 ? changed : accent, 0.85);
    };
    const flush = () => {
      paint(column, 1, positive);
      paint(column, 1, negative);
      positive = undefined;
      negative = undefined;
    };
    for (const [i, row] of rows.entries()) {
      const value = values[i];
      if (value === null) continue;
      const left = x(row);
      if (w >= 1) paint(left + gutter / 2, w - gutter, value);
      else {
        const pixel = floor(left + w / 2);
        if (pixel !== column) flush();
        column = pixel;
        if (value < 0) negative = smaller(negative ?? 0, value);
        else positive = larger(positive ?? 0, value);
      }
      hit(0, height, left, smaller(width, left + w), i);
    }
    flush();
  }

  // Inset labels keep the time scale aligned with other panels across the full viewport.
  for (const [at, label] of labels) {
    const size = label.length * 6.3 + 7;
    if (size > width / 2) continue;
    const left = histogram || heat ? width - size : 0;
    const mid = heat && at < top + 10 ? at + 7 : at - 7;
    rect(left, mid - 6, size, 12, surface, 0.88);
    text(left + 3, mid, label);
  }
  return plot;
});
