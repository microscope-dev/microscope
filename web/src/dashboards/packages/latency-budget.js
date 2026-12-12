globalThis.microscope.draw(({ rows, options, height }, { width }) => {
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
  return {
    type: "picture",
    width,
    height,
    caption,
    shapes,
    bands: spans.length > 0 ? [{ top: 0, end: height, spans }] : [],
  };
});
