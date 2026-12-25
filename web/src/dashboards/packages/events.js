// microscope: {"id":"team/logs@1","projection":"logs","options":{}}
const nanos = (unit) => unit === "ns" || unit === "nanoseconds";
const format = (n, suffix) => `${Number(n.toPrecision(4))} ${suffix}`.trim();

/** Nanoseconds since the epoch, or null for a value that is no time a clock can show. */
function epoch(value, unit) {
  const ns = Number(value) * (nanos(unit) ? 1 : 1e6);
  if (value === null || !(Math.abs(ns) <= 8.64e21)) return null;
  // Rounding an epoch to a double can carry the last nanosecond into the next ms.
  return nanos(unit) && /^-?\d{1,20}$/u.test(value) ? BigInt(value) : BigInt(Math.floor(ns));
}

function clock(value, unit, digits) {
  const ns = epoch(value, unit);
  if (ns === null) return "—";
  const local = globalThis.microscope.wall(ns);
  const ms = Number((local < 0n ? local - 999999n : local) / 1000000n);
  return new Date(ms).toISOString().slice(11, 11 + digits);
}

function duration(value, unit) {
  if (value === null) return "—";
  if (!nanos(unit)) return format(value, unit);
  if (!Number.isFinite(value) || value === 0) return "0 ms";
  const sign = value < 0 ? "-" : "";
  const abs = Math.abs(value);
  if (abs >= 59.95e9) {
    const totalSeconds = Math.round(abs / 1e9);
    const hours = Math.floor(totalSeconds / 3600);
    const minutes = Math.floor((totalSeconds % 3600) / 60);
    const seconds = totalSeconds % 60;
    if (hours > 0) return minutes > 0 ? `${sign}${hours}h ${minutes}m` : `${sign}${hours}h`;
    return seconds > 0 ? `${sign}${minutes}m ${seconds}s` : `${sign}${minutes}m`;
  }
  if (abs < 1000) return `${sign}${Math.round(abs)} ns`;
  if (abs < 1e6) return `${sign}${Number((abs / 1e3).toPrecision(3))} µs`;
  if (abs < 1e9) return `${sign}${Number((abs / 1e6).toPrecision(3))} ms`;
  return `${sign}${Number((abs / 1e9).toPrecision(3))} s`;
}

function timeAxis({ time, x }, extent, unit) {
  const scale = nanos(unit) ? 1 : 1e6;
  const start = /^-?\d{1,20}$/u.test(time)
    ? BigInt(time) * BigInt(scale)
    : BigInt(Math.round(Number(time) * scale));
  const from = start - BigInt(Math.round(x * scale));
  const to = from + BigInt(Math.round(extent * scale));
  if (to > from) return { fromNs: String(from), toNs: String(to) };
}

globalThis.microscope.draw((input, { width }) => {
  const { projection, height, rows, rowCount, units, step, top, extent } = input;
  const {
    ink,
    ink2 = ink,
    line = ink2,
    accent,
    bad,
    changed = accent,
    good,
  } = globalThis.microscope.theme;
  const shapes = [];
  const bands = [];
  const plot = { type: "visualization", width, height, shapes, bands, caption: "No data" };
  const rect = (x, y, w, h, fill, opacity = 1, radius = 0) => {
    if (w > 0) shapes.push({ type: "rect", x, y, width: w, height: h, fill, opacity, radius });
  };
  const text = (x, y, w, value, fill = ink, size = 11, weight = 400, anchor = "start") => {
    const limit = Math.min(1024, Math.floor(w / (size * 0.61)));
    if (limit < 1) return;
    const label = String(value ?? "—");
    shapes.push({
      type: "text",
      x,
      y,
      text: label.length > limit ? `${label.slice(0, limit - 1)}…` : label,
      family: "mono",
      baseline: "middle",
      anchor,
      size,
      weight,
      fill,
    });
  };
  if (rows.length === 0) {
    text(6, height / 2, width - 12, plot.caption, ink2);
    return plot;
  }

  const logs = projection === "logs";
  const traces = projection === "traces";
  const count = rowCount ?? rows.length;
  const noun = logs ? "log" : traces ? "trace" : projection === "waterfall" ? "span" : "event";
  plot.caption = `${count} ${noun}${count === 1 ? "" : "s"}`;
  const digits = width >= 340 ? 12 : width >= 224 ? 8 : 0;
  const timestamp = digits ? (digits === 12 ? 92 : 64) : 0;
  const service = units.service !== undefined && width >= 460 ? Math.min(160, width * 0.2) : 0;
  const meter = traces && width >= 350 ? Math.min(136, width * 0.18) : 0;
  const peak = input.peak;
  if (logs || traces) {
    const first = digits && rows.length > 0 ? epoch(rows[0].time, units.time) : null;
    if (first !== null) plot.caption += `, ${globalThis.microscope.zone(first)}`;
    if (meter && peak) plot.caption += `, max ${duration(peak, units.duration)}`;
  } else {
    plot.caption += `, ${duration(extent, units.duration)} elapsed`;
    if (extent > 0) plot.timeAxis = timeAxis(rows[0], extent, units.time);
    const ticks = width >= 480 ? 4 : 2;
    for (let i = 1; i < ticks; i++) rect((width * i) / ticks, 0, 1, height, line);
  }

  for (const [i, row] of rows.entries()) {
    const y = top + i * step;
    const mid = y + step / 2;
    let left = 0;
    let right = width;
    rect(0, y + step - 1, width, 1, line, 0.65);
    if (logs || traces) {
      let x = 6;
      if (timestamp) {
        text(x, mid, timestamp, clock(row.time, units.time, digits), ink2);
        x += timestamp;
      }
      if (logs) {
        const level = String(row.severity ?? "—")
          .slice(0, 12)
          .toUpperCase();
        const failed = /ERROR|FATAL|CRIT|PANIC/u.test(level);
        const color = failed
          ? bad
          : /WARN/u.test(level)
            ? changed
            : level === "INFO"
              ? accent
              : ink2;
        const badge = width < 160 ? 23 : 46;
        if (failed) rect(0, y, width, step - 1, bad, 0.05);
        rect(x, y + 4, badge, step - 8, color, 0.12, 3);
        text(
          x + badge / 2,
          mid,
          badge - 4,
          badge === 23 ? level.slice(0, 3) : level,
          color,
          10,
          600,
          "middle",
        );
        x += badge + 9;
      }
      if (service) {
        text(x, mid, service - 10, row.service, ink2, 11, 600);
        x += service;
      }
      if (logs) {
        const linked = row.link && width >= 340;
        text(x, mid, width - x - (linked ? 106 : 6), row.message, ink, 12);
        if (linked) text(width - 6, mid, 94, `Trace …${row.link}`, accent, 11, 500, "end");
      } else {
        const cost = duration(row.duration, units.duration);
        const end = width - 6 - Math.max(width < 160 ? 44 : 76, cost.length * 7 + 6) - meter;
        const id = String(row.trace ?? "—");
        const short = id.length > 10 ? `…${id.slice(-8)}` : id;
        const label = row.label || (!service && row.service);
        if (end - x >= 128 || !label) {
          text(x, mid, end - x - 6, short, accent);
          x += 78;
        }
        if (label) text(x, mid, end - x - 8, label, ink, 12);
        if (meter && row.duration !== null) {
          rect(end, mid - 3, meter, 6, line, 0.7, 2);
          rect(end, mid - 3, meter * (row.duration / (peak || 1)), 6, accent, 0.85, 2);
        }
        text(width - 6, mid, width - 12, cost, ink, 11, 600, "end");
      }
    } else {
      // The label floats over the interval: no gutter may shift the shared time cursor.
      left = (width * row.x) / (extent || 1);
      right = Math.min(width, left + Math.max(1, (width * row.duration) / (extent || 1)));
      const failed = /error|fail/iu.test(row.status);
      const retry = /\bretry\b/iu.test(row.label);
      const color = failed ? bad : retry ? good : accent;
      rect(left, y + 1, right - left, step - 2, color, 0.12);
      rect(left, y + step - 5, right - left, 4, color);
      const indent = Math.min((row.depth ?? 0) * 12, Math.floor(width / 5), 108);
      if (indent) {
        rect(indent - 2, y, 1, 10, ink2, 0.65);
        rect(indent - 2, y + 10, 6, 1, ink2, 0.65);
      }
      const state = failed ? "ERROR " : row.orphan ? "Missing parent " : "";
      const prefix = row.service && width >= 300 ? `${row.service}: ` : "";
      const cost = duration(row.duration, units.duration);
      const reserve = width >= 150 ? cost.length * 7 + 14 : 0;
      const x = 6 + indent;
      text(
        x,
        mid - 2,
        width - x - reserve,
        `${state}${prefix}${row.label ?? "—"}`,
        failed || retry ? color : ink,
        width < 150 ? 10 : 11,
        indent ? 400 : 600,
      );
      if (reserve) text(width - 6, mid - 2, reserve, cost, ink, 11, 500, "end");
    }
    if (right > left)
      bands.push({
        top: Math.max(0, y),
        end: Math.min(height, y + step),
        spans: [[left, right, i]],
      });
  }
  return plot;
});
