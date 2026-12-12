// microscope: {"id":"team/line@1","projection":"line","options":{}}
const compact = (n) => String(Number(n.toPrecision(4)));
const fit = (s, n) => (s.length > n ? `${s.slice(0, Math.max(0, n - 1))}…` : s);
const weight = (n, unit) =>
  unit === "ns" || unit === "nanoseconds"
    ? `${compact(n / 1e6)} ms`
    : `${compact(n)} ${unit ?? ""}`;

globalThis.microscope.draw((input, { width }) => {
  const { rows, height, projection: mark, units, step, top, extent } = input;
  const {
    ink,
    ink2 = ink,
    line = ink2,
    accent,
    changed = accent,
    bad,
    good,
    series,
  } = globalThis.microscope.theme;
  const shapes = [];
  const bands = [];
  let axisDuration = mark === "timeline" || mark === "waterfall" ? extent : 0;
  const clock = (time, precision = 12) => {
    if (time === null) return "—";
    const ns = units.time === "ns" || units.time === "nanoseconds";
    const ms = ns && /^-?\d+$/u.test(time) ? Number(BigInt(time) / 1000000n) : Number(time);
    const date = new Date(ms);
    return Number.isFinite(date.getTime()) ? date.toISOString().slice(11, 11 + precision) : "—";
  };
  let caption = rows.length > 0 ? mark : "No data";
  const text = (x, y, label, size = 12, fill = ink, anchor = "start", family = "sans") =>
    shapes.push({
      type: "text",
      x,
      y,
      anchor,
      family,
      text: String(label).slice(0, 1024),
      baseline: "middle",
      size,
      fill,
    });
  const rect = (x, y, w, h, fill, opacity = 1) =>
    shapes.push({ type: "rect", x, y, width: w, height: h, fill, opacity });
  const hit = (y, end, left, right, i) => {
    const start = Math.max(y, 0);
    const bottom = Math.min(height, end);
    if (bottom <= start || right <= left) return;
    if (bands.at(-1)?.top !== start) bands.push({ top: start, end: bottom, spans: [] });
    bands.at(-1).spans.push([left, right, i]);
  };
  if (rows.length === 0) text(8, height / 2, caption);
  else if (mark === "stat") {
    caption = rows[0].value === null ? "No value" : `${rows[0].value} ${units.value}`;
    text(8, height / 2, caption, Math.min(38, Math.max(12, width / caption.length)));
    hit(0, height, 0, width, 0);
  } else if (mark === "flame" || mark === "differential") {
    caption = `Inclusive ${units.value === "nanoseconds" ? "ms" : units.value}`;
    const columns = Math.ceil(width);
    const dense = rows.length > 1000 && columns * Math.ceil(height) <= 16 * 1024 * 1024;
    const pixels = dense ? new Uint8ClampedArray(columns * Math.ceil(height) * 4) : null;
    const paint = (x, y, end, rgb) => {
      const color = [...rgb, 170];
      for (let j = Math.max(0, Math.round(y)); j < Math.min(height, y + step - 1); j++) {
        for (let k = x; k < end; k++) pixels.set(color, 4 * (j * columns + k));
      }
    };
    for (const [i, r] of rows.entries()) {
      const { x, y, end, name, baseline, inclusive } = r;
      const delta = mark === "differential" ? inclusive - baseline : 0;
      const color =
        delta > 0
          ? bad
          : delta < 0
            ? good
            : (series[(name.codePointAt(0) + name.length) % series.length] ?? accent);
      const w = end - x;
      if (pixels) {
        const rgb =
          delta > 0
            ? [218, 82, 65]
            : delta < 0
              ? [35, 174, 120]
              : [221, 114 + (name.length % 80), 64];
        paint(x, y, end, rgb);
      } else rect(x, y, Math.max(1, w - 1), step - 1, color, 0.52);
      const cost = weight(inclusive, units.value);
      const reserve = w > 95 + cost.length * 7 ? cost.length * 7 + 10 : 0;
      if (reserve) text(end - 6, y + step / 2, cost, 11, ink, "end", "mono");
      if (w > 24)
        text(
          x + 5,
          y + step / 2,
          fit(name, Math.floor((w - 10 - reserve) / 7)),
          11,
          ink,
          "start",
          "mono",
        );
      hit(y, y + step - 1, x, end, i);
    }
    if (pixels)
      shapes.unshift({
        type: "image",
        x: 0,
        y: 0,
        width,
        height,
        pixels,
        columns,
        rows: Math.ceil(height),
        smooth: false,
      });
  } else if (["line", "bars", "histogram", "heatmap"].includes(mark)) {
    const histogram = mark === "histogram";
    const heat = mark === "heatmap";
    const values = rows.map((r) => (heat || histogram ? r.count : r.value));
    const max = Math.max(0, ...values);
    const min = Math.min(0, ...values);
    const axes = mark === "line" && width >= 200 && height >= 84;
    const base = axes ? height - 26 : height * 0.94;
    const y = (value) => base - ((base - height * 0.07) * (value - min)) / (max - min || 1);
    const bins = [...new Set(rows.map((r) => r.bucket))].toSorted((a, b) => b - a);
    const levels = new Map(bins.map((bucket, i) => [bucket, i]));
    const times = [...new Set(rows.map((r) => r.x))];
    const stride = Math.min(...times.slice(1).map((t, i) => t - times[i]), extent || 1);
    if (!histogram) axisDuration = extent + stride;
    const w = histogram ? width / rows.length : (width * stride) / (extent + stride);
    if (axes) {
      const ticks = Math.min(4, Math.floor((base - 12) / 30));
      for (let tick = 0; tick <= ticks; tick++) {
        const v = min + ((max - min || 1) * tick) / ticks;
        rect(0, y(v), width, 1, line, 0.85);
        text(2, y(v) - 6, `${compact(v)} ${units.value ?? ""}`, 10, ink2);
      }
      let next = 0;
      for (const r of rows) {
        const x = (width * r.x) / (extent + stride) + w / 2;
        if (x < next) continue;
        const precision = stride >= 60e9 ? 5 : stride >= 1e9 ? 8 : 12;
        const half = precision * 3.5;
        const center = Math.max(half, Math.min(width - half, x));
        if (center < next) continue;
        rect(x, base, 1, 4, ink2);
        text(center, height - 10, clock(r.time, precision), 10, ink2, "middle", "mono");
        next = center + 2 * half + 16;
      }
    }
    const h = height / bins.length;
    const order = rows.map((_, i) => i);
    if (heat) order.sort((a, b) => rows[b].bucket - rows[a].bucket);
    let previous;
    let edge = 0;
    let lastTop;
    for (const i of order) {
      const r = rows[i];
      const value = values[i];
      if (value === null) {
        previous = undefined;
        continue;
      }
      const left = histogram ? i * w : (width * r.x) / (extent + stride);
      const x = left + w / 2;
      const level = levels.get(r.bucket);
      const bottom = heat ? level * h : 0;
      const right = Math.min(width, left + w);
      if (mark === "line") {
        if (previous)
          shapes.push({
            type: "line",
            x1: previous.x,
            y1: previous.y,
            x2: x,
            y2: y(value),
            stroke: accent,
            strokeWidth: 2,
          });
        previous = { x, y: y(value) };
        shapes.push({
          type: "circle",
          x,
          y: y(value),
          r: w > 12 ? 3.5 : 2,
          fill: accent,
          select: `rows[${i}]`,
        });
      } else if (heat) rect(left, bottom, w, h, accent, 0.1 + 0.9 * (value / (max || 1)));
      else
        rect(
          left,
          Math.min(y(0), y(value)),
          w * 0.9,
          Math.max(1, Math.abs(y(value) - y(0))),
          accent,
        );
      if (lastTop !== bottom) edge = 0;
      hit(bottom, heat ? (level + 1) * h : height, Math.max(left, edge), right, i);
      lastTop = bottom;
      edge = right;
    }
    caption = values.every((v) => v === null)
      ? "No values"
      : `${compact(min)} – ${compact(max)} ${units.value ?? units.count ?? ""}${axes ? " · UTC" : ""}`;
  } else {
    if (mark === "logs") caption = "Logs · UTC";
    if (mark === "waterfall") caption = `${weight(extent, units.duration)} elapsed`;
    for (const [i, r] of rows.entries()) {
      const y = top + i * step;
      let x = 4;
      let fill = ink;
      let label;
      let left = 0;
      let right = width;
      if (mark === "logs") {
        const severity = String(r.severity ?? "—").toUpperCase();
        const color = /ERROR|FATAL/u.test(severity) ? bad : /WARN/u.test(severity) ? changed : ink2;
        const mid = y + step / 2;
        const linked = r.link && width >= 340;
        rect(0, y + step - 1, width, 1, line, 0.6);
        text(3, mid, clock(r.time), 11, ink2, "start", "mono");
        rect(94, y + 3, 46, step - 6, color, 0.12);
        text(117, mid, fit(severity, 6), 11, color, "middle", "mono");
        if (linked) text(width - 4, mid, `Trace …${r.link}`, 11, accent, "end", "mono");
        const service = r.service && width > 440 ? `${r.service} · ` : "";
        x = 149;
        label = fit(
          `${service}${r.message ?? "—"}`,
          Math.floor((width - x - (linked ? 100 : 0)) / 7),
        );
      } else if (mark === "traces")
        label = `${r.time}  ${r.trace}  ${r.duration ?? "—"} ${units.duration}`;
      else if (mark === "table")
        label = r.cells
          .map((c, j) => `${input.columns[j]}: ${String(c ?? "—").slice(0, 512)}`)
          .join("   ");
      else if (mark === "waterfall" || mark === "timeline") {
        left = (width * r.x) / (extent || 1);
        right = Math.min(width, left + Math.max(1, (width * r.duration) / (extent || 1)));
        const failed = /error|fail/iu.test(r.status);
        const retry = /\bretry\b/iu.test(r.label);
        const color = failed ? bad : retry ? good : accent;
        rect(left, y + 2, right - left, step - 4, color, 0.21);
        rect(left, y + 2, right - left, 2, color);
        x += (r.depth ?? 0) * 10;
        const duration = weight(r.duration, units.duration);
        const service = r.service ? `${r.service} · ` : "";
        const state = failed ? "ERROR · " : r.orphan ? "Missing parent · " : "";
        if (failed || retry) fill = color;
        label = `${state}${service}${r.label}  ${duration}`;
      } else if (mark === "ranked" || mark === "breakdown") {
        if (r.value !== null)
          rect(0, y + 1, (width * Math.abs(r.value)) / (extent || 1), step - 2, accent, 0.3);
        label = `${r.label}  ${r.value ?? "—"} ${units.value}`;
      } else {
        if (mark === "tree") x += r.depth * 10;
        const delta = r.inclusive - r.baseline;
        label =
          mark === "comparison"
            ? `${r.baseline} → ${r.inclusive} (${delta > 0 ? "+" : ""}${delta})  ${r.name}`
            : `${r.self} self  ${r.inclusive} total  ${r.name}`;
      }
      text(x, y + step / 2, label, 12, fill);
      hit(y, y + step, left, right, i);
    }
  }
  const visualization = { type: "visualization", width, height, caption, shapes, bands };
  if (axisDuration > 0 && rows.length > 0) {
    const scale = units.time === "ns" || units.time === "nanoseconds" ? 1 : 1e6;
    const { time, x } = rows[0];
    const start = /^-?\d{1,20}$/u.test(time)
      ? BigInt(time) * BigInt(scale)
      : BigInt(Math.round(Number(time) * scale));
    const from = start - BigInt(Math.round(x * scale));
    const to = from + BigInt(Math.round(axisDuration * scale));
    if (to > from) visualization.timeAxis = { fromNs: String(from), toNs: String(to) };
  }
  return visualization;
});
