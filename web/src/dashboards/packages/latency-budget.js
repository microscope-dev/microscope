// microscope: {"id":"team/latency-budget@1","projection":"latency","options":{"above":200}}
globalThis.microscope.draw(({ rows, options, height, units }, { width }) => {
  const { bad, good } = globalThis.microscope.theme;
  const shapes = [];
  const spans = [];
  const max = Math.max(options.above, ...rows.map((r) => r.value));
  let breaches = 0;
  for (const [i, { value }] of rows.entries()) {
    if (value === null) continue;
    const over = value > options.above;
    if (over) breaches++;
    const h = Math.max(1, (height * value) / max);
    const x = (width * i) / rows.length;
    const end = (width * (i + 1)) / rows.length;
    shapes.push({
      type: "rect",
      x,
      y: height - h,
      width: (end - x) * 0.9,
      height: h,
      fill: over ? bad : good,
    });
    spans.push([x, end, i]);
  }
  const caption = `${breaches} over ${options.above} ms`;
  const visualization = {
    type: "visualization",
    width,
    height,
    caption,
    shapes,
    bands: spans.length > 0 ? [{ top: 0, end: height, spans }] : [],
  };
  // Equal-width bars have a linear clock only for equally spaced buckets.
  const stride = rows[1]?.x ?? 1;
  if (rows.length > 0 && stride > 0 && rows.every((row, i) => row.x === i * stride)) {
    const scale = units.time === "ns" || units.time === "nanoseconds" ? 1 : 1e6;
    const { time } = rows[0];
    const from = /^-?\d{1,20}$/u.test(time)
      ? BigInt(time) * BigInt(scale)
      : BigInt(Math.round(Number(time) * scale));
    const to = from + BigInt(Math.round(rows.length * stride * scale));
    if (to > from) visualization.timeAxis = { fromNs: String(from), toNs: String(to) };
  }
  return visualization;
});
