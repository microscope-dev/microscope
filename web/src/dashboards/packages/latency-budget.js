// microscope: {"id":"team/latency-budget@1","projection":"latency","options":{"above":200}}
globalThis.microscope.draw(({ rows, options: { above }, height, units, extent }, { width }) => {
  const { ink, ink2 = ink, bad, accent } = globalThis.microscope.theme;
  const shapes = [];
  const spans = [];
  const plot = { type: "visualization", width, height, shapes, bands: [] };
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
      family: "mono",
      size: 11,
      fill: ink2,
    });
  let stride = Infinity;
  let peak = -Infinity;
  let breaches = 0;
  for (const [i, { value, x }] of rows.entries()) {
    if (i > 0) {
      const gap = x - rows[i - 1].x;
      if (!gap) throw new Error("Return one latency per timestamp");
      stride = Math.min(stride, gap);
    }
    if (value === null) continue;
    if (value < 0) throw new Error("Latency must be non-negative");
    peak = Math.max(value, peak);
    if (value > above) breaches++;
  }
  if (peak === -Infinity) {
    plot.caption = "No latency data";
    text(width / 2, height / 2, plot.caption, "middle");
    return plot;
  }
  if (rows.length === 1) stride = 1;
  const duration = extent + stride;
  const scale = units.time === "ns" || units.time === "nanoseconds" ? 1 : 1e6;
  const { time } = rows[0];
  const from = /^-?\d{1,20}$/u.test(time)
    ? BigInt(time) * BigInt(scale)
    : BigInt(Math.round(Number(time) * scale));
  const to = from + BigInt(Math.round(duration * scale));
  if (to > from) plot.timeAxis = { fromNs: String(from), toNs: String(to) };
  const axes = height >= 120 && width >= 225;
  const bottom = axes ? height - 24 : height;
  const space = bottom - (axes ? 30 : height * 0.1);
  const y = (value) => bottom - space * (value / Math.max(above, peak));
  const limit = y(above);
  const w = (width * stride) / duration;
  const gap = Math.min(6, w * 0.2);
  for (const [i, row] of rows.entries()) {
    if (row.value === null) continue;
    const x = (width * row.x) / duration;
    const end = Math.min(width, (width * (row.x + stride)) / duration);
    const at = y(row.value);
    if (row.value > 0)
      rect(x + gap / 2, Math.max(limit, at), w - gap, bottom - Math.max(limit, at), accent, 0.8);
    if (row.value > above) rect(x + gap / 2, at, w - gap, limit - at, bad);
    const start = Math.max(x, spans.at(-1)?.[1] ?? 0);
    if (end > start) spans.push([start, end, i]);
  }
  for (let x = 0; x < width; x += 8) rect(x, limit, Math.min(5, width - x), 1, ink);
  if (axes) {
    text(1, 10, `Budget ${above} ms`);
    text(width - 1, 10, `Peak ${Number(peak.toPrecision(5))} ms`, "end");
    const clock = (ns) =>
      new Date(Number(globalThis.microscope.wall(ns) / 1000000n))
        .toISOString()
        .slice(duration * scale >= 86400e9 ? 0 : 11, duration * scale < 1e9 ? 23 : 19);
    text(1, height - 10, `${clock(from)} ${globalThis.microscope.zone(from)}`);
    text(width - 1, height - 10, clock(to), "end");
  }
  plot.caption = `${breaches} over ${above} ms`;
  plot.bands = [{ top: 0, end: height, spans }];
  return plot;
});
