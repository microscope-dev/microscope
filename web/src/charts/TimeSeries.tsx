import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { uniqueId } from "../ui/focus";
import { devicePixelRatioNow, fit } from "./canvas";
import { createXZoom } from "./interaction";
import { formatNumber } from "./scale";
import { syncGroup, type Cursor } from "./sync";
import { chartColors, themeVersion } from "./theme";
import {
  drawTimeSeries,
  extentOf,
  formatX,
  MARGIN,
  nearest,
  type Plot,
  positionOf,
  type Series,
  type View,
  type XAxis,
  xStep,
} from "./timeseries";

import styles from "./charts.module.css";

export interface TimeSeriesProps {
  label: string;
  series: readonly Series[];
  xAxis?: XAxis;
  /** Everything there is to show; the data's own extent when absent. */
  domain?: View | null;
  /** The zoomed window; null shows everything. Pass with onView to keep it in the URL. */
  view?: View | null;
  onView?: (view: View | null) => void;
  /** Charts with the same sync name share a crosshair. */
  sync?: string;
  yMin?: number;
  formatY?: (value: number) => string;
  /** Spans to shade, such as gaps in the data. */
  bands?: readonly View[];
}

/**
 * A HiDPI Canvas2D line, step, or area chart. Drag to brush-zoom, Ctrl+wheel or pinch to zoom,
 * Shift+drag or one-finger drag to pan, double-click to reset. From the keyboard, arrows move
 * the crosshair, + and - zoom around it, and 0 resets.
 */
export function TimeSeries(props: TimeSeriesProps) {
  const me = {};
  const describedBy = uniqueId("chart-summary");
  const axis = () => props.xAxis ?? "time";
  const full = createMemo(() => props.domain ?? extentOf(props.series));

  const [size, setSize] = createSignal({ width: 0, height: 0 });
  const [hover, setHover] = createSignal<number | null>(null);
  const local = createSignal<Cursor | null>(null);
  const shared = () => (props.sync ? syncGroup(props.sync) : local);
  const cursor = createMemo(() => hover() ?? shared()[0]()?.x ?? null);
  const [said, setSaid] = createSignal("");
  // Where the plot starts, in CSS pixels; the last draw sets it from its widest y label.
  const [left, setLeft] = createSignal<number>(MARGIN.left);

  let canvas: HTMLCanvasElement | undefined;
  let plot: Plot | null = null;
  let pending = 0;

  // A Solid signal reads its old value until the next flush, so keys pressed back to back
  // read the crosshair from here.
  let pointed: number | null = null;
  const point = (x: number | null) => {
    pointed = x;
    setHover(x);
    shared()[1](x === null ? null : { x, source: me });
  };

  const zoomer = createXZoom({
    full,
    view: () => props.view,
    onView: () => props.onView,
    plotLeft: left,
    plotWidth: () => Math.max(1, size().width - left() - MARGIN.right),
    onHover: point,
  });
  const { view, brush, zoom, setView } = zoomer;

  const draw = () => {
    pending = 0;
    const shown = view();
    const { width, height } = size();
    if (!canvas || !shown || width === 0 || height === 0) {
      return;
    }
    const dpr = devicePixelRatioNow();
    const ctx = fit(canvas, width, height, dpr);
    if (!ctx) {
      return;
    }
    plot = drawTimeSeries(ctx, {
      width: canvas.width,
      height: canvas.height,
      dpr,
      view: shown,
      series: props.series,
      colors: chartColors(),
      xAxis: axis(),
      yMin: props.yMin,
      formatY: props.formatY,
      brush: brush(),
      cursor: cursor(),
      bands: props.bands,
    });
    setLeft(plot.left / dpr);
    canvas.dataset.drawn = String(Number(canvas.dataset.drawn ?? 0) + 1);
    // What the x axis spans, for tests.
    canvas.dataset.view = `${shown.x0} ${shown.x1}`;
  };

  createEffect(
    () =>
      [
        view(),
        size(),
        brush(),
        cursor(),
        themeVersion(),
        props.series,
        props.yMin,
        props.bands,
      ] as const,
    () => {
      if (pending === 0) {
        pending = requestAnimationFrame(draw);
      }
    },
  );

  onSettled(() => {
    const element = canvas?.parentElement;
    if (!element) {
      return;
    }
    const measure = () => setSize({ width: element.clientWidth, height: element.clientHeight });
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(pending);
      const [current, setCurrent] = shared();
      if (current()?.source === me) {
        setCurrent(null);
      }
    };
  });

  const readoutAt = (x: number | null) => {
    const shown = view();
    if (x === null || !shown) {
      return null;
    }
    const step = xStep(axis(), shown.x1 - shown.x0, Math.max(1, size().width - left()));
    const format = props.formatY ?? formatNumber;
    return {
      x,
      title: formatX(axis(), x, Math.min(step, 1000)),
      rows: props.series.map((series, index) => {
        const at = nearest(series.xs, x);
        const y = at === -1 ? Number.NaN : (series.ys[at] ?? Number.NaN);
        return {
          id: series.id,
          label: series.label,
          // Lines wrap through the 8 series colors, so the swatch must too.
          color: (((series.color ?? index + 1) - 1) % 8) + 1,
          value: Number.isNaN(y) ? "no data" : format(y),
        };
      }),
    };
  };
  const readout = createMemo(() => readoutAt(cursor()));

  const announce = () => {
    const shown = readoutAt(pointed);
    if (shown) {
      setSaid(`${shown.title}: ${shown.rows.map((row) => `${row.label} ${row.value}`).join(", ")}`);
    }
  };

  const onKey = (event: KeyboardEvent) => {
    const shown = view();
    if (!shown) {
      return;
    }
    const span = shown.x1 - shown.x0;
    const at = pointed ?? shared()[0]()?.x ?? (shown.x0 + shown.x1) / 2;
    const step = span / (event.shiftKey ? 10 : 50);
    let handled = true;
    switch (event.key) {
      case "ArrowLeft":
        point(Math.max(shown.x0, at - step));
        break;
      case "ArrowRight":
        point(Math.min(shown.x1, at + step));
        break;
      case "Home":
        point(shown.x0);
        break;
      case "End":
        point(shown.x1);
        break;
      case "+":
      case "=":
        zoom(0.5, at);
        break;
      case "-":
        zoom(2, at);
        break;
      case "0":
        setView(null);
        break;
      default:
        handled = false;
    }
    if (handled) {
      event.preventDefault();
      announce();
    }
  };

  const summary = () => {
    const shown = view();
    if (!shown) {
      return "No data.";
    }
    const step = xStep(axis(), shown.x1 - shown.x0, Math.max(1, size().width));
    return `${props.series.length} series from ${formatX(axis(), shown.x0, step)} to ${formatX(axis(), shown.x1, step)}. Arrow keys move the crosshair, plus and minus zoom, 0 resets.`;
  };

  const readoutPlace = () => {
    const shown = readout();
    if (!shown || !plot) {
      return { left: "0px" };
    }
    const x = positionOf(plot, shown.x);
    // Past the middle it sits left of the crosshair, so it never leaves the chart. It is pinned
    // by its right edge: a percentage in `left` is of the chart's width, not the readout's.
    return x > size().width / 2 ? { right: `${size().width - x + 8}px` } : { left: `${x + 8}px` };
  };

  return (
    <div class={styles.chart}>
      <canvas
        ref={(element) => {
          canvas = element;
          zoomer.bind(element);
        }}
        // No ARIA widget fits a chart; application is the role for custom keyboard controls.
        // oxlint-disable-next-line jsx-a11y/no-interactive-element-to-noninteractive-role
        role="application"
        aria-roledescription="chart"
        aria-label={props.label}
        aria-describedby={describedBy}
        tabindex="0"
        class={styles.canvas}
        data-zoomed={zoomer.committed() ? "" : undefined}
        {...zoomer.handlers}
        onPointerLeave={(event) => {
          if (!zoomer.active() && event.pointerType !== "touch") {
            point(null);
          }
        }}
        onDblClick={() => setView(null)}
        onKeyDown={onKey}
        onBlur={() => point(null)}
      />
      <p id={describedBy} class="visually-hidden">
        {summary()}
      </p>
      <p class="visually-hidden" aria-live="polite">
        {said()}
      </p>
      <Show when={readout()}>
        {(shown) => (
          <div class={styles.readout} style={readoutPlace()} aria-hidden="true">
            <div class={styles.readoutTitle}>{shown().title}</div>
            <For each={shown().rows}>
              {(row) => (
                <div class={styles.readoutRow}>
                  <span
                    class={styles.swatch}
                    style={{ background: `var(--chart-series-${row.color})` }}
                  />
                  <span class={styles.readoutLabel}>{row.label}</span>
                  <span class={styles.readoutValue}>{row.value}</span>
                </div>
              )}
            </For>
          </div>
        )}
      </Show>
    </div>
  );
}
