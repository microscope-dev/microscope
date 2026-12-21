import { createSignal, flush } from "solid-js";
import { describe, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { hairline, nextFrame } from "../src/charts/canvas";
import { chartColors } from "../src/charts/theme";
import { drawTimeSeries, MARGIN, type Series, type View } from "../src/charts/timeseries";
import { TimeSeries } from "../src/charts/TimeSeriesChart";
import { setPrefs } from "../src/prefs";
import { expectBudget, measure, PERF } from "./perf";
import { expectAccessible, render, settleTransitions } from "./render";

const START = Date.UTC(2026, 11, 2, 14, 0, 0);

/** A deterministic hour of per-second CPU samples with one sharp spike and a gap. */
function cpu(): Series[] {
  const xs = Array.from({ length: 3600 }, (_, at) => START + at * 1000);
  const mean = xs.map((_, at) => {
    if (at >= 1500 && at < 1530) {
      return Number.NaN;
    }
    return 30 + 8 * Math.sin(at / 180) + 3 * Math.sin(at / 13);
  });
  const peak = mean.map((value, at) => (at === 2400 ? 97 : value + 12 + 4 * Math.cos(at / 40)));
  return [
    { id: "mean", label: "fleet mean", xs, ys: mean, kind: "area" },
    { id: "peak", label: "peak host", xs, ys: peak, kind: "step", color: 3 },
  ];
}

const drawCount = (name = "CPU over time") =>
  Number((page.getByRole("application", { name }).element() as HTMLElement).dataset.drawn ?? 0);

/** Waits until every chart on the page has drawn its latest state. */
async function nextFrames(): Promise<void> {
  flush();
  await expect
    .poll(() => [...document.querySelectorAll("canvas")].every((each) => each.dataset.drawn))
    .toBe(true);
  // A draw is always one animation frame behind the change that asked for it.
  await nextFrame();
}

function mountChart(
  props: { series?: Series[]; sync?: string; label?: string; width?: number } = {},
): { view: () => View | null } {
  const [view, setView] = createSignal<View | null>(null);
  render(() => (
    <div style={{ width: `${props.width ?? 600}px`, height: "220px" }}>
      <TimeSeries
        label={props.label ?? "CPU over time"}
        series={props.series ?? cpu()}
        view={view()}
        onView={setView}
        yMin={0}
        {...(props.sync ? { sync: props.sync } : {})}
      />
    </div>
  ));
  return { view };
}

const chart = (name = "CPU over time") => page.getByRole("application", { name });

const rgb = (color: string) => (color.match(/\d+/gu) ?? []).slice(0, 3).map(Number);

describe("time series", () => {
  test("lines are crisp: a flat line covers exactly one device pixel row at 1x and 2x", () => {
    for (const dpr of [1, 2]) {
      const canvas = document.createElement("canvas");
      canvas.width = 400 * dpr;
      canvas.height = 200 * dpr;
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      if (!ctx) {
        throw new Error("no 2d context");
      }
      const xs = Array.from({ length: 50 }, (_, at) => at);
      const colors = chartColors();
      drawTimeSeries(ctx, {
        width: canvas.width,
        height: canvas.height,
        dpr,
        view: { x0: 0, x1: 49 },
        series: [{ id: "flat", label: "flat", xs, ys: xs.map(() => 37.3), kind: "step" }],
        colors,
        xAxis: "number",
        yMin: 0,
      });
      const column = Math.round((MARGIN.left + 150) * dpr);
      const pixels = ctx.getImageData(column, 0, 1, canvas.height).data;
      const line = rgb(colors.series[0] ?? "");
      const surface = rgb(colors.surface);
      const grid = rgb(colors.grid);
      const rows: number[] = [];
      for (let y = 0; y < canvas.height; y += 1) {
        const here = [pixels[y * 4], pixels[y * 4 + 1], pixels[y * 4 + 2]];
        if (here.every((value, at) => value === line[at])) {
          rows.push(y);
        } else {
          // Anything else is the background or a grid line: no blended, smeared pixels.
          const known = [surface, grid].some((each) =>
            here.every((value, at) => value === each[at]),
          );
          expect(known, `dpr ${dpr} row ${y} is ${here.join(",")}`).toBe(true);
        }
      }
      expect(rows).toHaveLength(hairline(dpr));
      expect((rows.at(-1) ?? 0) - (rows[0] ?? 0)).toBe(hairline(dpr) - 1);
    }
  });

  test("y labels wider than the gutter push the plot right instead of being cut off", () => {
    for (const dpr of [1, 2]) {
      const canvas = document.createElement("canvas");
      canvas.width = 400 * dpr;
      canvas.height = 200 * dpr;
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      if (!ctx) {
        throw new Error("no 2d context");
      }
      const colors = chartColors();
      const xs = [0, 1, 2];
      const plot = drawTimeSeries(ctx, {
        width: canvas.width,
        height: canvas.height,
        dpr,
        view: { x0: 0, x1: 2 },
        series: [{ id: "s", label: "s", xs, ys: [0.2, 0.9, 1.4] }],
        colors,
        xAxis: "number",
        yMin: 0,
        formatY: (value) => `${value} cores of CPU`,
      });
      expect(plot.left).toBeGreaterThan(Math.round(MARGIN.left * dpr));
      // The first two device pixel columns hold nothing but the background.
      const surface = rgb(colors.surface);
      const edge = ctx.getImageData(0, 0, 2, canvas.height).data;
      for (let at = 0; at < edge.length; at += 4) {
        expect([edge[at], edge[at + 1], edge[at + 2]], `dpr ${dpr} pixel ${at / 4}`).toEqual(
          surface,
        );
      }
    }
  });

  test("drag brushes a zoom window, double-click resets, and an empty chart says so", async () => {
    await page.viewport(1000, 700);
    const { view } = mountChart();
    await nextFrames();
    const element = chart().element() as HTMLCanvasElement;
    expect(drawCount()).toBeGreaterThan(0);
    const plotWidth = 600 - MARGIN.left - MARGIN.right;
    await userEvent.dragAndDrop(chart(), chart(), {
      sourcePosition: { x: MARGIN.left + plotWidth * 0.25, y: 100 },
      targetPosition: { x: MARGIN.left + plotWidth * 0.5, y: 100 },
    });
    flush();
    const span = 3599 * 1000;
    const zoomed = view();
    expect(zoomed).not.toBeNull();
    // Within a pixel of the dragged positions.
    expect(Math.abs((zoomed?.x0 ?? 0) - (START + span * 0.25))).toBeLessThan(span / plotWidth);
    expect(Math.abs((zoomed?.x1 ?? 0) - (START + span * 0.5))).toBeLessThan(span / plotWidth);
    await nextFrames();
    expect(element.dataset.zoomed).toBe("");

    await userEvent.dblClick(chart());
    flush();
    expect(view()).toBeNull();
    await expectAccessible();
  });

  test("a drag that starts in the label gutter does not zoom", async () => {
    await page.viewport(1000, 700);
    const { view } = mountChart();
    await nextFrames();
    await userEvent.dragAndDrop(chart(), chart(), {
      sourcePosition: { x: 4, y: 100 },
      targetPosition: { x: MARGIN.left + 300, y: 100 },
    });
    flush();
    expect(view()).toBeNull();
  });

  test("the readout swatch wraps past 8 series like the lines do", async () => {
    await page.viewport(1000, 700);
    const xs = [START, START + 1000];
    mountChart({
      series: Array.from({ length: 9 }, (_, at) => ({
        id: `s${at}`,
        label: `s${at}`,
        xs,
        ys: [at, at],
      })),
    });
    await nextFrames();
    await userEvent.hover(chart(), { position: { x: 300, y: 100 } });
    flush();
    const swatches = [
      ...document.querySelectorAll<HTMLElement>("canvas ~ div[aria-hidden='true'] span"),
    ]
      .map((each) => each.style.background)
      .filter((each) => each.startsWith("var("));
    expect(swatches.at(-1)).toBe("var(--chart-series-1)");
  });

  test("the readout stays in the chart beside the crosshair on either half", async () => {
    // Past the middle it flips to the crosshair's left. It once moved left by the chart's whole
    // width instead of its own, off the chart's left edge.
    await page.viewport(1000, 700);
    mountChart();
    await nextFrames();
    const box = (chart().element() as HTMLElement).getBoundingClientRect();
    const widths = new Set<number>();
    // Back and forth, so a side left set from the last hover would stretch it.
    for (const x of [100, 500, 100, 500]) {
      await userEvent.hover(chart(), { position: { x, y: 100 } });
      flush();
      const shown = document.querySelector<HTMLElement>("canvas ~ div[aria-hidden='true']");
      expect(shown).not.toBeNull();
      const readout = (shown as HTMLElement).getBoundingClientRect();
      widths.add(Math.round(readout.width));
      const crosshair = box.left + x;
      expect(readout.left).toBeGreaterThanOrEqual(box.left);
      expect(readout.right).toBeLessThanOrEqual(box.right);
      if (x < box.width / 2) {
        expect(readout.left).toBeGreaterThan(crosshair);
      } else {
        expect(readout.right).toBeLessThan(crosshair);
      }
    }
    expect(widths.size).toBe(1);
  });

  test("touch: one finger pans, two fingers pinch-zoom around their midpoint, a tap reads out", async () => {
    await page.viewport(390, 844);
    const { view } = mountChart({ width: 360 });
    await nextFrames();
    const element = chart().element() as HTMLCanvasElement;
    const box = element.getBoundingClientRect();
    const touch = (type: string, pointerId: number, x: number) => {
      element.dispatchEvent(
        new PointerEvent(type, {
          pointerId,
          pointerType: "touch",
          clientX: box.left + x,
          clientY: box.top + 100,
          isPrimary: pointerId === 1,
          bubbles: true,
        }),
      );
      flush();
    };
    const plotWidth = 360 - MARGIN.left - MARGIN.right;
    const span = 3599 * 1000;
    const at = (x: number) => START + ((x - MARGIN.left) / plotWidth) * span;

    // Spread two fingers from 40px apart to 160px apart around x=200: 4x zoom there.
    touch("pointerdown", 1, 180);
    touch("pointerdown", 2, 220);
    touch("pointermove", 1, 120);
    touch("pointermove", 2, 280);
    touch("pointerup", 1, 120);
    touch("pointerup", 2, 280);
    const pinched = view();
    expect(pinched).not.toBeNull();
    expect(((pinched?.x1 ?? 0) - (pinched?.x0 ?? 0)) / span).toBeCloseTo(0.25, 3);
    // The value under the fingers' midpoint stayed put.
    const middle =
      (pinched?.x0 ?? 0) +
      ((200 - MARGIN.left) / plotWidth) * ((pinched?.x1 ?? 0) - (pinched?.x0 ?? 0));
    expect(Math.abs(middle - at(200))).toBeLessThan(1000);

    // Dragging one finger right by a quarter of the plot moves the window back in time.
    const before = view();
    touch("pointerdown", 3, 200);
    touch("pointermove", 3, 200 + plotWidth / 4);
    touch("pointerup", 3, 200 + plotWidth / 4);
    const panned = view();
    const width = (before?.x1 ?? 0) - (before?.x0 ?? 0);
    expect((before?.x0 ?? 0) - (panned?.x0 ?? 0)).toBeCloseTo(width / 4, -1);

    touch("pointerdown", 4, 100);
    touch("pointerup", 4, 100);
    await nextFrames();
    expect(document.querySelector("[aria-hidden='true'] div")?.textContent).toMatch(
      /^\d\d:\d\d:\d\d$/u,
    );
  });

  test("charts in a sync group share the crosshair and readout", async () => {
    await page.viewport(1000, 700);
    mountChart({ sync: "fleet", label: "Top chart" });
    mountChart({ sync: "fleet", label: "Bottom chart" });
    await nextFrames();
    await userEvent.hover(chart("Top chart"), { position: { x: 300, y: 100 } });
    await nextFrames();
    const readouts = [
      ...document.querySelectorAll<HTMLElement>("canvas ~ div[aria-hidden='true']"),
    ];
    expect(readouts).toHaveLength(2);
    expect(readouts[0]?.textContent).toBe(readouts[1]?.textContent);
    expect(readouts[0]?.textContent).toContain("peak host");
    render(() => <button type="button">Elsewhere</button>);
    await userEvent.hover(page.getByRole("button", { name: "Elsewhere" }));
    await nextFrames();
    expect(document.querySelectorAll("canvas ~ div[aria-hidden='true']")).toHaveLength(0);
  });

  test("keyboard moves the crosshair, announces values, zooms, and resets", async () => {
    await page.viewport(1000, 700);
    const { view } = mountChart();
    await nextFrames();
    (chart().element() as HTMLElement).focus();
    await userEvent.keyboard("{Home}{ArrowRight}");
    flush();
    const live = document.querySelector("[aria-live='polite']");
    expect(live?.textContent).toMatch(/^14:01:\d\d: fleet mean [\d.]+, peak host [\d.]+$/u);
    await userEvent.keyboard("+");
    flush();
    const zoomed = view();
    expect(((zoomed?.x1 ?? 0) - (zoomed?.x0 ?? 0)) / (3599 * 1000)).toBeCloseTo(0.5, 6);
    await userEvent.keyboard("0");
    flush();
    expect(view()).toBeNull();
  });

  test("a single-sample spike stays visible when 3600 points share 548 pixels", async () => {
    await page.viewport(1000, 700);
    mountChart();
    await nextFrames();
    const element = chart().element() as HTMLCanvasElement;
    const ctx = element.getContext("2d");
    const colors = chartColors();
    const red = rgb(colors.series[2] ?? "");
    // The spike reaches 97 on a 0 to 100 axis, so the peak series' color appears near the top.
    const top = Math.round(MARGIN.top * window.devicePixelRatio);
    const band =
      ctx?.getImageData(0, top, element.width, Math.round(8 * window.devicePixelRatio)).data ?? [];
    let found = false;
    for (let at = 0; at < band.length; at += 4) {
      found ||= band[at] === red[0] && band[at + 1] === red[1] && band[at + 2] === red[2];
    }
    expect(found).toBe(true);
  });

  // Golden PNGs are pinned to Linux FreeType/fontconfig rendering.
  const goldenTest = test.skipIf(!/Linux/u.test(navigator.userAgent));

  for (const theme of ["light", "dark"] as const) {
    goldenTest(`matches the ${theme} golden`, async () => {
      await page.viewport(800, 400);
      setPrefs({ mode: theme });
      await document.fonts.load("11px 'IBM Plex Sans'");
      mountChart({ width: 640 });
      settleTransitions();
      await nextFrames();
      await expect.element(chart()).toMatchScreenshot(`timeseries-${theme}`);
    });
  }

  // Few points draw as segments rather than per-pixel bars, so they get their own golden.
  for (const theme of ["light", "dark"] as const) {
    goldenTest(`matches the ${theme} golden for sparse line, step, and area series`, async () => {
      await page.viewport(800, 400);
      setPrefs({ mode: theme });
      await document.fonts.load("11px 'IBM Plex Sans'");
      const xs = Array.from({ length: 24 }, (_, at) => START + at * 150_000);
      mountChart({
        label: "Sparse series",
        width: 640,
        series: [
          {
            id: "area",
            label: "queue",
            xs,
            ys: xs.map((_, at) => 10 + 6 * Math.sin(at / 3)),
            kind: "area",
          },
          {
            id: "step",
            label: "replicas",
            xs,
            ys: xs.map((_, at) => 30 + 10 * Math.floor(at / 6)),
            kind: "step",
            color: 2,
          },
          {
            id: "line",
            label: "p99",
            xs,
            ys: xs.map((_, at) => 55 + 15 * Math.cos(at / 4)),
            kind: "line",
            color: 3,
          },
        ],
      });
      settleTransitions();
      await nextFrames();
      await expect.element(chart("Sparse series")).toMatchScreenshot(`timeseries-sparse-${theme}`);
    });
  }

  test("100k points pan and zoom in under 8ms a frame", PERF, async () => {
    const canvas = document.createElement("canvas");
    canvas.width = 2400;
    canvas.height = 600;
    const ctx = canvas.getContext("2d");
    if (!ctx) {
      throw new Error("no 2d context");
    }
    const count = 100_000;
    const xs = new Float64Array(count);
    const mean = new Float64Array(count);
    const peak = new Float64Array(count);
    for (let at = 0; at < count; at += 1) {
      xs[at] = START + at * 100;
      mean[at] = 40 + 20 * Math.sin(at / 900) + ((at * 7919) % 97) / 10;
      peak[at] = (mean[at] ?? 0) + 15 + ((at * 104_729) % 89) / 5;
    }
    const series: Series[] = [
      { id: "mean", label: "mean", xs, ys: mean, kind: "area" },
      { id: "peak", label: "peak", xs, ys: peak, kind: "step" },
    ];
    const colors = chartColors();
    const full = (count - 1) * 100;
    const costs = await measure(40, (frame) => {
      // Alternate panning across the whole range and zooming between 100% and 5%.
      const width = full * (frame % 2 === 0 ? 1 - (frame / 40) * 0.95 : 0.3);
      const x0 = START + ((full - width) * frame) / 39;
      drawTimeSeries(ctx, {
        width: canvas.width,
        height: canvas.height,
        dpr: 2,
        view: { x0, x1: x0 + width },
        series,
        colors,
        xAxis: "time",
        yMin: 0,
      });
      // Reading a pixel waits for the drawing to finish, so the time includes rasterizing.
      ctx.getImageData(0, 0, 1, 1);
    });
    expectBudget("100k-point pan/zoom frame", costs, "p95", 8);
  });
});
