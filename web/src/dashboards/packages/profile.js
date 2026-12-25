// microscope: {"id":"team/flame@1","projection":"flame","options":{}}
const stripTrailingArgs = (text) => {
  const trimmed = text
    .replace(
      /\)\s+(?:const|noexcept|override|final)(?:\s+(?:const|noexcept|override|final))*\s*$/u,
      ")",
    )
    .trimEnd();
  if (!trimmed.endsWith(")")) return text;
  let depth = 0;
  for (let i = trimmed.length - 1; i >= 0; i -= 1) {
    const ch = trimmed[i];
    if (ch === ")") depth += 1;
    else if (ch === "(") {
      depth -= 1;
      if (depth === 0) {
        const head = trimmed.slice(0, i).trimEnd();
        return head.length > 0 ? head : text;
      }
    }
  }
  return text;
};

const stripTemplates = (text) => {
  if (!text.includes("<") || !text.includes(">")) return text;
  let out = "";
  let depth = 0;
  for (const ch of text) {
    if (ch === "<") depth += 1;
    else if (ch === ">" && depth > 0) depth -= 1;
    else if (depth === 0) out += ch;
  }
  return depth === 0 ? out : text;
};

const fit = (name, space) => {
  const n = Math.min(1024, Math.floor(space / 7));
  if (n < 2) return "";
  if (name.length <= n) return name;
  // Drop arguments, template params, return types, and leading namespaces before truncating.
  let s = stripTrailingArgs(name);
  if (s.length <= n) return s;
  const noTemplates = stripTemplates(s).replaceAll(/\s+/gu, " ").trim();
  if (noTemplates.length > 0) {
    s = noTemplates;
    if (s.length <= n) return s;
  }
  const lastSpace = s.lastIndexOf(" ");
  if (lastSpace > 0 && s.includes("::", lastSpace)) {
    const qualified = s.slice(lastSpace + 1);
    if (qualified.length > 0) {
      s = qualified;
      if (s.length <= n) return s;
    }
  }
  if (s.includes("::")) {
    const parts = s.split("::").filter((part) => part.length > 0);
    for (let start = 1; start < parts.length; start += 1) {
      const candidate = parts.slice(start).join("::");
      s = candidate;
      if (candidate.length <= n) return candidate;
    }
  }
  return s.length <= n ? s : `${s.slice(0, n - 1)}…`;
};

const percent = (part, whole) => {
  if (!whole) return "—";
  const p = (part / whole) * 100;
  if (p > 0 && p < 0.1) return "<0.1%";
  if (p > 99.9 && p < 100) return ">99.9%";
  return `${Number(p.toFixed(1))}%`;
};

// A frame keeps its color across zoom levels and changes in sibling order.
const seriesIndex = (name, count) => {
  let hash = 0;
  for (const c of name) hash = Math.imul(hash, 31) + c.codePointAt(0);
  return ((hash ^ (hash >>> 16)) >>> 0) % count;
};

const formatDurationNs = (ns) => {
  if (!Number.isFinite(ns) || ns === 0) return "0 ms";
  const sign = ns < 0 ? "-" : "";
  const abs = Math.abs(ns);
  if (abs >= 59.95e9) {
    const totalSeconds = Math.round(abs / 1e9);
    const hours = Math.floor(totalSeconds / 3600);
    const minutes = Math.floor((totalSeconds % 3600) / 60);
    const seconds = totalSeconds % 60;
    if (hours > 0) return minutes > 0 ? `${sign}${hours}h ${minutes}m` : `${sign}${hours}h`;
    return seconds > 0 ? `${sign}${minutes}m ${seconds}s` : `${sign}${minutes}m`;
  }
  if (abs >= 1e9) return `${sign}${Number((abs / 1e9).toPrecision(3))} s`;
  if (abs >= 1e6) return `${sign}${Number((abs / 1e6).toPrecision(3))} ms`;
  if (abs >= 1e3) return `${sign}${Number((abs / 1e3).toPrecision(3))} µs`;
  return `${sign}${Math.round(abs)} ns`;
};

const formatCount = (n) => {
  if (!Number.isFinite(n)) return "—";
  const abs = Math.abs(n);
  if (abs === 0 || Number.isInteger(n) || abs >= 1000) {
    return String(Math.round(n)).replaceAll(/\B(?=(\d{3})+$)/gu, ",");
  }
  return String(Number(n.toPrecision(3)));
};

globalThis.microscope.draw((input, { width }) => {
  const { projection, rows, height, step, top, units, profile } = input;
  const { ink, ink2 = ink, series, heat, good, bad, line = ink2 } = globalThis.microscope.theme;
  const diff = projection === "differential";
  const compare = projection === "comparison";
  const ns = units.value === "ns" || units.value === "nanoseconds";
  const value = (n) => (ns ? formatDurationNs(n) : formatCount(n));
  const withUnit = (n) => (ns || !units.value ? value(n) : `${value(n)} ${units.value}`);
  const signed = (n) => `${n > 0 ? "+" : ""}${value(n)}`;
  const color = (delta) => (delta > 0 ? bad : delta < 0 ? good : ink2);
  const shapes = [];
  const bands = [];
  const rect = (x, y, w, h, fill, opacity = 1) => {
    if (w > 0) shapes.push({ type: "rect", x, y, width: w, height: h, fill, opacity });
  };
  const text = (x, y, label, anchor = "start", fill = ink) => {
    if (label)
      shapes.push({
        type: "text",
        x,
        y: y + step / 2,
        text: label,
        size: 11,
        family: "mono",
        anchor,
        baseline: "middle",
        fill,
      });
  };
  const hit = (y, left, right, index) => {
    const start = Math.max(0, y);
    if (bands.at(-1)?.top !== start)
      bands.push({ top: start, end: Math.min(y + step, height), spans: [] });
    bands.at(-1).spans.push([left, right, index]);
  };
  const total = profile.current;
  let caption = withUnit(total);
  if (rows.length === 0) {
    caption = "No data";
    text(6, (height - step) / 2, caption, "start", ink2);
  } else if (projection === "flame" || diff) {
    caption = diff
      ? `Inclusive Δ: ${withUnit(profile.baseline)} → ${caption}`
      : `Inclusive: ${caption}`;
    const columns = Math.ceil(width);
    const lines = Math.ceil(Math.min(height, rows.at(-1).y + step));
    // Fill whole runs of pixels instead of shipping thousands of tiny shapes.
    const raster =
      rows.length > 1000 && columns * lines <= 16 * 1024 * 1024
        ? new Uint32Array(columns * lines)
        : null;
    const paints = new Map();
    if (raster)
      shapes.push({
        type: "image",
        x: 0,
        y: 0,
        width: columns,
        height: lines,
        columns,
        rows: lines,
        pixels: new Uint8ClampedArray(raster.buffer),
        smooth: false,
      });
    for (const [i, { x, y, end, name, inclusive, baseline, self }] of rows.entries()) {
      const delta = diff ? inclusive - baseline : 0;
      const fill = diff ? color(delta) : series[seriesIndex(name, series.length)];
      const opacity = diff
        ? delta
          ? 0.22 + (0.23 * Math.abs(delta)) / Math.max(inclusive, baseline)
          : 0.12
        : 0.45;
      const w = end - x;
      const right = w >= 3 ? end - 1 : end;
      if (raster) {
        const alpha = Math.round(opacity * 255);
        const key = `${fill}:${alpha}`;
        let paint = paints.get(key);
        if (paint === undefined) {
          const rgb = Number.parseInt(fill.slice(1), 16);
          const bytes = new Uint8Array([rgb >>> 16, rgb >>> 8, rgb, alpha]);
          paint = new Uint32Array(bytes.buffer)[0];
          paints.set(key, paint);
        }
        const bottom = Math.min(lines, Math.round(y + step - 1));
        for (let j = Math.max(0, Math.round(y)); j < bottom; j++)
          raster.fill(paint, j * columns + x, j * columns + right);
      } else rect(x, y, right - x, step - 1, fill, opacity);
      hit(y, x, end, i);
      if (w < 25) continue;
      let detail = "";
      if (w >= 72) {
        const cost = diff ? signed(delta) : percent(inclusive, total);
        const full = diff
          ? `${value(baseline)} → ${value(inclusive)}  ${cost}`
          : `${value(self)} self  ${value(inclusive)} incl  ${cost}`;
        const room = Math.floor((w - 19) / 7);
        if (room >= full.length + Math.min(12, name.length)) detail = full;
        else if (room >= cost.length + Math.min(5, name.length)) detail = cost;
      }
      text(x + 5, y, fit(name, w - 11 - (detail ? 8 + detail.length * 7 : 0)));
      text(end - 6, y, detail, "end");
    }
  } else {
    const tree = projection === "tree";
    const measure = (n) => (width >= 400 ? `${value(n)} ${percent(n, total)}` : value(n));
    const pairs = rows.map(({ self, inclusive, baseline }) =>
      compare
        ? [`${value(baseline)} → ${value(inclusive)}`, signed(inclusive - baseline)]
        : [`${measure(self)} self`, `${measure(inclusive)} incl`],
    );
    const col = (index) => Math.max(...pairs.map((pair) => pair[index].length)) * 7 + 12;
    const first = col(0);
    const last = col(1);
    const minNames = compare ? 180 : 140;
    const both = width >= first + last + minNames;
    const primary = tree || compare ? 1 : 0;
    const single = primary ? last : first;
    const reserve = both ? first + last : single + 80 <= width ? single : 0;
    const plot = width - reserve;
    const radius = compare && plot >= 240 ? Math.min(48, Math.floor((plot - 180) / 2)) : 0;
    const names = plot - radius * 2;
    caption = compare
      ? `Inclusive Δ: ${withUnit(profile.baseline)} → ${caption}`
      : `Self / inclusive: ${caption}`;
    for (const [i, r] of rows.entries()) {
      const y = top + i * step;
      const delta = compare ? r.inclusive - r.baseline : 0;
      let x = 5;
      if (compare) {
        const span = radius || names / 2;
        const center = plot - span;
        const length = (span * delta) / (input.peakDelta || 1);
        rect(
          center + Math.min(0, length),
          y + 5,
          Math.abs(length),
          step - 10,
          color(delta),
          radius ? 0.8 : 0.2,
        );
        rect(center, y, 1, step, ink2, radius ? 0.5 : 0.16);
      } else {
        rect(0, y + 1, plot * (r.inclusive / (total || 1)), step - 2, heat[0]);
        rect(0, y + 1, plot * (r.self / (total || 1)), step - 2, heat[1]);
        if (tree && r.depth) {
          x += Math.min(r.depth * 12, Math.floor(names / 3));
          rect(x - 9, y, 1, step / 2, ink2, 0.65);
          rect(x - 9, y + step / 2, 6, 1, ink2, 0.65);
        }
      }
      rect(plot, y + step - 1, reserve, 1, line, 0.6);
      text(x, y, fit(r.name, names - x - 4));
      if (both) text(width - last - 5, y, pairs[i][0], "end", compare || tree ? ink2 : ink);
      if (reserve)
        text(
          width - 5,
          y,
          pairs[i][both ? 1 : primary],
          "end",
          compare ? color(delta) : both && !tree ? ink2 : ink,
        );
      hit(y, 0, width, i);
    }
  }
  return { type: "visualization", width, height, caption, shapes, bands };
});
