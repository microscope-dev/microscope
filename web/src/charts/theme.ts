import { createSignal } from "solid-js";

import { rgbOf } from "./rgb";

/**
 * Canvas cannot read CSS variables, so charts resolve the semantic tokens to colors here. The
 * result is cached until the look changes: the root's attributes, the system color scheme, or
 * a font that finished loading.
 */
export interface ChartColors {
  surface: string;
  grid: string;
  axis: string;
  ink: string;
  muted: string;
  accent: string;
  series: readonly string[];
  heat: readonly string[];
  /** improve-3, improve-2, improve-1, neutral, regress-1, regress-2, regress-3. */
  diff: readonly string[];
  font: string;
  mono: string;
}

const [version, setVersion] = createSignal(0);
let generation = 0;
let cached: { generation: number; colors: ChartColors } | null = null;
let watching = false;

const bump = () => {
  generation += 1;
  setVersion(generation);
};

function watch(): void {
  if (watching) {
    return;
  }
  watching = true;
  new MutationObserver(bump).observe(document.documentElement, {
    attributes: true,
    attributeFilter: [
      "data-theme",
      "data-mode",
      "data-density",
      "data-ui-font",
      "data-code-font",
      "style",
      "class",
    ],
  });
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", bump);
  document.fonts.addEventListener("loadingdone", bump);
}

/** Read inside an effect to redraw when the theme changes. */
export function themeVersion(): number {
  watch();
  return version();
}

const range = (prefix: string, from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, at) => `--${prefix}-${from + at}`);

export function chartColors(): ChartColors {
  watch();
  if (cached?.generation === generation) {
    return cached.colors;
  }
  const probe = document.createElement("span");
  probe.style.position = "absolute";
  probe.style.visibility = "hidden";
  document.body.append(probe);
  const read = (token: string) => {
    probe.style.color = `var(${token})`;
    return `rgb(${rgbOf(getComputedStyle(probe).color).join(", ")})`;
  };
  const style = getComputedStyle(document.body);
  const colors: ChartColors = {
    surface: read("--bg-surface"),
    grid: read("--chart-grid"),
    axis: read("--chart-axis"),
    ink: read("--ink-primary"),
    muted: read("--ink-muted"),
    accent: read("--accent"),
    series: range("chart-series", 1, 8).map((token) => read(token)),
    heat: range("chart-heat", 0, 6).map((token) => read(token)),
    diff: [
      "--diff-improve-3",
      "--diff-improve-2",
      "--diff-improve-1",
      "--diff-neutral",
      "--diff-regress-1",
      "--diff-regress-2",
      "--diff-regress-3",
    ].map((token) => read(token)),
    font: style.getPropertyValue("--font-sans").trim() || "sans-serif",
    mono: style.getPropertyValue("--font-mono").trim() || "monospace",
  };
  probe.remove();
  cached = { generation, colors };
  return colors;
}
