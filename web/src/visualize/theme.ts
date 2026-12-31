import { createSignal } from "solid-js";

import { rgbOf } from "./rgb";

type Rgb = readonly [number, number, number];

/**
 * Canvas and Wasm visualizers cannot read CSS variables, so semantic tokens are resolved to
 * colors here. The result is cached until the look changes: the root's attributes, the system
 * color scheme, or a font that finished loading.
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

export interface Palette {
  ink: string;
  ink2: string;
  ink3: string;
  paper: string;
  surface: string;
  line: string;
  accent: string;
  changed: string;
  good: string;
  bad: string;
  series: string[];
  /** From few to many, for heatmaps. */
  heat: string[];
}

const [version, setVersion] = createSignal(0);
let generation = 0;
let cached: { generation: number; colors: ChartColors; palette: Palette } | null = null;
let observer: MutationObserver | null = null;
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
  observer = new MutationObserver(bump);
  observer.observe(document.documentElement, {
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

const asRgb = ([r, g, b]: Rgb): string => `rgb(${r}, ${g}, ${b})`;

/** A color as #rrggbb, which visualizers parse. */
const asHex = ([r, g, b]: Rgb): string =>
  `#${[r, g, b].map((part) => part.toString(16).padStart(2, "0")).join("")}`;

function resolveTheme(): { colors: ChartColors; palette: Palette } {
  watch();
  // Drain synchronous DOM attribute mutations before checking the cache so callers
  // reading immediately after toggling `data-mode`/`data-theme` see fresh colors.
  if (observer !== null && observer.takeRecords().length > 0) {
    bump();
  }
  if (cached?.generation === generation) {
    return cached;
  }
  const probe = document.createElement("span");
  probe.style.position = "absolute";
  probe.style.visibility = "hidden";
  document.body.append(probe);
  const read = (token: string): Rgb => {
    probe.style.color = `var(${token})`;
    return rgbOf(getComputedStyle(probe).color);
  };
  const style = getComputedStyle(document.body);
  const surface = read("--bg-surface");
  const ink = read("--ink-primary");
  const muted = read("--ink-muted");
  const accent = read("--accent");
  const series = range("chart-series", 1, 8).map((token) => read(token));
  const heat = range("chart-heat", 0, 6).map((token) => read(token));
  const colors: ChartColors = {
    surface: asRgb(surface),
    grid: asRgb(read("--chart-grid")),
    axis: asRgb(read("--chart-axis")),
    ink: asRgb(ink),
    muted: asRgb(muted),
    accent: asRgb(accent),
    series: series.map((rgb) => asRgb(rgb)),
    heat: heat.map((rgb) => asRgb(rgb)),
    diff: [
      "--diff-improve-3",
      "--diff-improve-2",
      "--diff-improve-1",
      "--diff-neutral",
      "--diff-regress-1",
      "--diff-regress-2",
      "--diff-regress-3",
    ].map((token) => asRgb(read(token))),
    font: style.getPropertyValue("--font-sans").trim() || "sans-serif",
    mono: style.getPropertyValue("--font-mono").trim() || "monospace",
  };
  const palette: Palette = {
    ink: asHex(ink),
    ink2: asHex(muted),
    ink3: asHex(read("--ink-subtle")),
    paper: asHex(read("--bg-canvas")),
    surface: asHex(surface),
    line: asHex(read("--border-subtle")),
    accent: asHex(accent),
    changed: asHex(read("--status-warn")),
    good: asHex(read("--status-ok")),
    bad: asHex(read("--status-err")),
    series: series.map((rgb) => asHex(rgb)),
    heat: heat.map((rgb) => asHex(rgb)),
  };
  probe.remove();
  cached = { generation, colors, palette };
  return cached;
}

export function chartColors(): ChartColors {
  return resolveTheme().colors;
}

export function visualPalette(): Palette {
  return resolveTheme().palette;
}
