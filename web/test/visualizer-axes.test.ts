import { readFileSync } from "node:fs";
import path from "node:path";
import vm from "node:vm";

import { describe, expect, test } from "vitest";

import { validate } from "../src/visualize/visualization";

const VISUALIZERS_DIR = path.resolve(import.meta.dirname, "../../views/visualizers");

const palette = {
  ink: "#1b2230",
  ink2: "#3f4756",
  ink3: "#565e6d",
  paper: "#f6f7f9",
  surface: "#ffffff",
  line: "#d8dce3",
  accent: "#2463c4",
  changed: "#a85b00",
  good: "#1f7a4d",
  bad: "#c0322b",
  series: ["#2463c4", "#d97b1c", "#3b8f4e", "#c9a21b", "#8a54c2", "#1c97a0", "#d977a8", "#6a5a3a"],
  heat: ["#f2f5fb", "#d2dff3", "#a8c1e8", "#7a9fdb", "#2463c4", "#214f95", "#1e3966"],
};

const context = {
  previous: null,
  paths: {},
  width: 640,
  theme: "light",
  palette,
  utc: true,
};

function runVisualizer(name: string, input: unknown, timeoutMs = 500) {
  const source = readFileSync(path.join(VISUALIZERS_DIR, `${name}.js`), "utf8");
  let drawFn: ((input: unknown, ctx: typeof context) => unknown) | null = null;
  const tag = (type: string) => (props: Record<string, unknown>) => ({ type, ...props });
  const microscope = {
    theme: palette,
    draw: (fn: (input: unknown, ctx: typeof context) => unknown) => {
      drawFn = fn;
    },
    visualization: (v: Record<string, unknown>) => ({ type: "visualization", ...v }),
    rect: tag("rect"),
    circle: tag("circle"),
    line: tag("line"),
    polyline: tag("polyline"),
    polygon: tag("polygon"),
    path: tag("path"),
    text: tag("text"),
    group: tag("group"),
    image: tag("image"),
    format: {
      compact: (n: number) =>
        new Intl.NumberFormat("en-US", { notation: "compact", maximumFractionDigits: 1 }).format(n),
    },
    color: {
      scale: (_value: number, colors: string[]) => colors[0] ?? "#000000",
    },
  };
  const sandbox = vm.createContext({ microscope, inputArg: input, contextArg: context });
  vm.runInContext(source, sandbox, { filename: `${name}.js`, timeout: timeoutMs });
  if (!drawFn) {
    throw new Error(`${name}.js did not call microscope.draw`);
  }
  sandbox.drawFn = drawFn;
  const raw: unknown = vm.runInContext("drawFn(inputArg, contextArg)", sandbox, {
    filename: `${name}.js`,
    timeout: timeoutMs,
  });
  return validate(structuredClone(raw));
}

const DBL_MAX = Number.MAX_VALUE;

describe("built-in JS visualizer axes (phase 0 regression)", () => {
  test("DBL_MAX terminates cleanly in all five axis visualizers", () => {
    expect(() => runVisualizer("bar-chart", { values: [1, 2, DBL_MAX] })).not.toThrow();
    expect(() => runVisualizer("box-plot", { groups: [[1, 2, DBL_MAX]] })).not.toThrow();
    expect(() => runVisualizer("histogram", { values: [1, 2, DBL_MAX] })).not.toThrow();
    expect(() => runVisualizer("line-plot", { values: [1, 2, DBL_MAX] })).not.toThrow();
    expect(() => runVisualizer("scatter-plot", { x: [1, 2], y: [1, DBL_MAX] })).not.toThrow();
  });

  test("line-plot log scale terminates up to DBL_MAX", () => {
    expect(() => runVisualizer("line-plot", { values: [1, DBL_MAX], log: true })).not.toThrow();
  });

  test("1 ms span of nanosecond timestamps places axis ticks inside the chart", () => {
    const ns = Array.from({ length: 50 }, (_, i) => 1_798_675_203_456_789_000 + i * 2e4);
    const ys = Array.from({ length: 50 }, (_, i) => i);

    const scatter = runVisualizer("scatter-plot", { x: ns, y: ys });
    const scatterTickTexts = scatter.shapes.filter((s) => s.type === "text" && s.y > 270);
    expect(scatterTickTexts.length).toBeGreaterThan(0);
    for (const s of scatterTickTexts) {
      if (s.type === "text") {
        expect(s.x).toBeGreaterThanOrEqual(0);
        expect(s.x).toBeLessThanOrEqual(scatter.width);
      }
    }

    const hist = runVisualizer("histogram", { values: ns });
    const histBottomTicks = hist.shapes.filter((s) => s.type === "text" && s.y > 220);
    expect(histBottomTicks.length).toBeGreaterThan(0);
    for (const s of histBottomTicks) {
      if (s.type === "text") {
        expect(s.x).toBeGreaterThanOrEqual(0);
        expect(s.x).toBeLessThanOrEqual(hist.width);
      }
    }

    const line = runVisualizer("line-plot", { x: ns, values: ys });
    const lineBottomTicks = line.shapes.filter((s) => s.type === "text" && s.y > 200);
    expect(lineBottomTicks.length).toBeGreaterThan(0);
    for (const s of lineBottomTicks) {
      if (s.type === "text") {
        expect(s.x).toBeGreaterThanOrEqual(0);
        expect(s.x).toBeLessThanOrEqual(line.width);
      }
    }

    const box = runVisualizer("box-plot", { groups: [ns] });
    const boxTicks = box.shapes.filter((s) => s.type === "text");
    expect(boxTicks.length).toBeGreaterThan(0);
    for (const s of boxTicks) {
      if (s.type === "text") {
        expect(s.x).toBeGreaterThanOrEqual(0);
        expect(s.x).toBeLessThanOrEqual(box.width);
      }
    }
  });
});
