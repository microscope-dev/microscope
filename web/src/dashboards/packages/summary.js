// microscope: {"id":"team/ranked@1","projection":"ranked","options":{}}
globalThis.microscope.draw((input, { width }) => {
  const { rows, projection, units, height, step, top, rowCount } = input;
  const {
    ink,
    ink2 = ink,
    accent,
    changed = accent,
    line = ink2,
    series,
  } = globalThis.microscope.theme;
  const shapes = [];
  const bands = [];
  const plot = { type: "visualization", width, height, shapes, bands };
  const rect = (x, y, w, h, fill, opacity = 1) => {
    if (w > 0 && h > 0) shapes.push({ type: "rect", x, y, width: w, height: h, fill, opacity });
  };
  const text = (x, y, label, space, anchor = "start", fill = ink, size = 12) => {
    const count = Math.min(1024, Math.floor(space / (size * 0.64)));
    if (count < 1) return;
    const s = String(label ?? "—").replaceAll(/\s+/gu, " ");
    shapes.push({
      type: "text",
      x,
      y,
      text: s.length > count ? `${s.slice(0, count - 1)}…` : s,
      family: "mono",
      baseline: "middle",
      size,
      anchor,
      fill,
    });
  };
  const hit = (y, h, i) =>
    bands.push({ top: Math.max(0, y), end: Math.min(height, y + h), spans: [[0, width, i]] });
  const format = (value, unit = units.value) => {
    if (value === null) return "—";
    if (unit === "timestamp" && /^-?\d{1,20}$/u.test(value))
      return new Date(Number(globalThis.microscope.wall(BigInt(value)) / 1000000n))
        .toISOString()
        .slice(11, 19);
    if (unit === "ns" || unit === "nanoseconds") {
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
      if (abs >= 1e9) return `${sign}${Number((abs / 1e9).toPrecision(3))} s`;
      if (abs >= 1e6) return `${sign}${Number((abs / 1e6).toPrecision(3))} ms`;
      if (abs >= 1e3) return `${sign}${Number((abs / 1e3).toPrecision(3))} µs`;
      return `${sign}${Math.round(abs)} ns`;
    }
    const s = String(value);
    const grouped = /^-?\d{4,24}$/u.test(s) ? s.replaceAll(/\B(?=(\d{3})+$)/gu, ",") : s;
    return unit ? `${grouped} ${unit}` : grouped;
  };
  if (!rowCount) {
    plot.caption = "No data";
    text(4, height / 2, plot.caption, width - 8);
  } else if (projection === "stat") {
    const value = rows[0].value;
    const label = input.valueLabel;
    const display = value === null ? "No value" : format(input.exact, units.value);
    const size = Math.min(52, height * 0.42, Math.max(11, (width - 12) / (0.64 * display.length)));
    const mid = height / 2;
    text(5, mid, display, width - 8, "start", value === null ? ink2 : ink, size);
    if (label && height >= 76) text(6, mid - size / 2 - 12, label, width - 12, "start", ink2, 11);
    plot.caption = value === null ? "No value" : `${label}: ${input.exact} ${units.value}`.trim();
    hit(0, height, 0);
  } else if (projection === "table") {
    const { columns, types } = input;
    const count = Math.min(columns.length, Math.max(1, Math.floor(width / 78)), 24);
    const extra = columns.length - count;
    const colWidth = width / (count || 1);
    const size = width < 320 ? 10 : 12;
    const numeric = types
      .slice(0, count)
      .map((type) => !["string", "timestamp", "bool", "boolean"].includes(type));
    const cell = (j, y, label, color) => {
      text(
        colWidth * j + (numeric[j] ? colWidth - 5 : 5),
        y,
        label,
        colWidth - 10,
        numeric[j] ? "end" : "start",
        color,
        size,
      );
    };
    if (top > 0) {
      rect(0, 0, width, top, accent, 0.09);
      for (let j = 0; j < count; j++) cell(j, top - step / 2, columns[j], ink2);
    }
    for (const [i, row] of rows.entries()) {
      const y = top + i * step;
      rect(0, y + step - 1, width, 1, line, 0.7);
      for (let j = 0; j < count; j++) {
        const value = row.cells[j];
        const label =
          types[j] === "duration"
            ? format(value, "ns")
            : types[j] === "timestamp"
              ? format(value, "timestamp")
              : numeric[j]
                ? format(value, "")
                : value;
        cell(j, y + step / 2, label, value === null ? ink2 : ink);
      }
      hit(y, step, i);
    }
    plot.caption = `${rowCount} rows, ${columns.length} columns${extra ? `, ${extra} more on hover` : ""}`;
  } else {
    const { minimum, maximum, sum } = input;
    const share = projection === "breakdown";
    const tiny = width < 320;
    const size = tiny ? 10 : 12;
    const labelWidth = Math.floor(width * (tiny ? 0.43 : 0.35));
    const valueWidth = Math.min(width * 0.32, share && !tiny ? 155 : 105);
    const track = width - labelWidth - valueWidth;
    const range = maximum - minimum || 1;
    const zero = share ? labelWidth : labelWidth - track * (minimum / range);
    for (const [i, row] of rows.entries()) {
      const y = top + i * step;
      const mid = y + step / 2;
      const { value, label } = row;
      const part = sum > 0 && value !== null ? value / sum : null;
      const percent =
        part === null
          ? "—"
          : part > 0 && part < 0.001
            ? "<0.1%"
            : `${Number((100 * part).toFixed(1))}%`;
      const color = share
        ? (series[(input.first + i) % series.length] ?? accent)
        : value < 0
          ? changed
          : accent;
      text(2, mid, label, labelWidth - 8, "start", ink, size);
      if (share) rect(labelWidth, mid - 4, track, 8, line, 0.7);
      else rect(zero, y + 2, 1, step - 4, ink2, 0.6);
      if (value !== null) {
        const w = track * (share ? (part ?? 0) : value / range);
        rect(zero + Math.min(0, w), mid - (share ? 4 : 6), Math.abs(w), share ? 8 : 12, color, 0.9);
      }
      const amount = format(value, units.value);
      if (share) {
        text(width - 2, mid, percent, valueWidth - 6, "end", ink, size);
        if (valueWidth >= 124) text(width - 67, mid, amount, valueWidth - 72, "end", ink2, 11);
      } else text(width - 2, mid, amount, valueWidth - 6, "end", ink, size);
      hit(y, step, i);
    }
    plot.caption = share
      ? `${format(sum, units.value)} total, ${rowCount} groups`
      : `${rowCount} groups, highest first`;
  }
  plot.caption = plot.caption.slice(0, 512);
  return plot;
});
