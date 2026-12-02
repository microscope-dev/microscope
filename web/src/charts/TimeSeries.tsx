import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { uniqueId } from "../ui/focus";
import { devicePixelRatioNow, fit } from "./canvas";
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
  valueAt,
  type View,
  type XAxis,
  xStep,
} from "./timeseries";

import styles from "./charts.module.css";

export interface TimeSeriesProps {
  label: string;
  series: readonly Series[];
  xAxis?: XAxis;
  /** The zoomed window; null shows everything. Pass with onView to keep it in the URL. */
  view?: View | null;
  onView?: (view: View | null) => void;
  /** Charts with the same sync name share a crosshair. */
  sync?: string;
  yMin?: number;
  formatY?: (value: number) => string;
}

/** Drags shorter than this, in CSS pixels, are clicks or taps. */
const DRAG = 4;

type Gesture =
  | { kind: "brush"; pointer: number; from: number; to: number }
  | { kind: "pan"; pointer: number; startX: number; start: View; moved: boolean }
  | { kind: "pinch"; start: View; a: number; b: number; ids: [number, number] };

function clampView(view: View, full: View): View | null {
  const fullSpan = full.x1 - full.x0;
  const span = Math.min(Math.max(view.x1 - view.x0, fullSpan * 1e-6), fullSpan);
  if (span >= fullSpan * (1 - 1e-9)) {
    return null;
  }
  const x0 = Math.min(Math.max(view.x0, full.x0), full.x1 - span);
  return { x0, x1: x0 + span };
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
  const full = createMemo(() => extentOf(props.series));

  const [own, setOwn] = createSignal<View | null>(null);
  // A pan or pinch in progress shows here and is committed when the fingers lift.
  const [live, setLive] = createSignal<View | null | undefined>();
  const committed = () => (props.onView ? (props.view ?? null) : own());
  const setView = (next: View | null) => (props.onView ? props.onView(next) : setOwn(next));
  const view = createMemo((): View | null => {
    const extent = full();
    if (!extent) {
      return null;
    }
    const chosen = live();
    const shown = chosen === undefined ? committed() : chosen;
    return shown ? (clampView(shown, extent) ?? extent) : extent;
  });

  const [size, setSize] = createSignal({ width: 0, height: 0 });
  const [brush, setBrush] = createSignal<readonly [number, number] | null>(null);
  const [hover, setHover] = createSignal<number | null>(null);
  const shared = props.sync ? syncGroup(props.sync) : createSignal<Cursor | null>(null);
  const cursor = createMemo(() => hover() ?? shared[0]()?.x ?? null);
  const [said, setSaid] = createSignal("");

  let canvas: HTMLCanvasElement | undefined;
  let plot: Plot | null = null;
  let pending = 0;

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
    });
    canvas.dataset.drawn = String(Number(canvas.dataset.drawn ?? 0) + 1);
  };

  createEffect(
    () => [view(), size(), brush(), cursor(), themeVersion(), props.series, props.yMin] as const,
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
      if (shared[0]()?.source === me) {
        shared[1](null);
      }
    };
  });

  const cssX = (event: PointerEvent | WheelEvent | MouseEvent) =>
    event.clientX - (canvas?.getBoundingClientRect().left ?? 0);
  const plotWidth = () => (plot ? plot.width / plot.dpr : 1);

  // A Solid signal reads its old value until the next flush, so keys pressed back to back
  // read the crosshair from here.
  let pointed: number | null = null;
  const point = (x: number | null) => {
    pointed = x;
    setHover(x);
    shared[1](x === null ? null : { x, source: me });
  };

  const zoom = (factor: number, anchor: number) => {
    const shown = view();
    const extent = full();
    if (!shown || !extent) {
      return;
    }
    setView(
      clampView(
        { x0: anchor - (anchor - shown.x0) * factor, x1: anchor + (shown.x1 - anchor) * factor },
        extent,
      ),
    );
  };

  const shift = (start: View, pixels: number): View | null => {
    const extent = full();
    if (!extent) {
      return null;
    }
    const delta = (-pixels / plotWidth()) * (start.x1 - start.x0);
    return clampView({ x0: start.x0 + delta, x1: start.x1 + delta }, extent);
  };

  let gesture: Gesture | null = null;
  const touches = new Map<number, number>();

  const startPan = (pointer: number, x: number) => {
    const start = view();
    gesture = start ? { kind: "pan", pointer, startX: x, start, moved: false } : null;
  };

  const onDown = (event: PointerEvent) => {
    if (!plot) {
      return;
    }
    const x = cssX(event);
    try {
      canvas?.setPointerCapture(event.pointerId);
    } catch {
      // The pointer already lifted; the gesture still ends on pointerup.
    }
    if (event.pointerType === "touch") {
      touches.set(event.pointerId, x);
      if (touches.size === 1) {
        startPan(event.pointerId, x);
      } else if (touches.size === 2) {
        const [first, second] = [...touches.entries()];
        const start = view();
        if (first && second && start) {
          gesture = { kind: "pinch", start, a: first[1], b: second[1], ids: [first[0], second[0]] };
        }
      }
      return;
    }
    if (event.button === 1 || (event.button === 0 && event.shiftKey)) {
      event.preventDefault();
      startPan(event.pointerId, x);
    } else if (event.button === 0) {
      gesture = { kind: "brush", pointer: event.pointerId, from: x, to: x };
    }
  };

  const onMove = (event: PointerEvent) => {
    const x = cssX(event);
    if (event.pointerType === "touch") {
      touches.set(event.pointerId, x);
    }
    if (!gesture) {
      if (plot && event.pointerType !== "touch") {
        const inside = x * plot.dpr >= plot.left && x * plot.dpr <= plot.left + plot.width;
        point(inside ? valueAt(plot, x) : null);
      }
      return;
    }
    if (gesture.kind === "brush" && event.pointerId === gesture.pointer) {
      gesture.to = x;
      setBrush(Math.abs(gesture.to - gesture.from) >= DRAG ? [gesture.from, gesture.to] : null);
      if (plot) {
        point(valueAt(plot, x));
      }
    } else if (gesture.kind === "pan" && event.pointerId === gesture.pointer) {
      gesture.moved ||= Math.abs(x - gesture.startX) >= DRAG;
      if (gesture.moved) {
        setLive(shift(gesture.start, x - gesture.startX));
      }
    } else if (gesture.kind === "pinch" && plot) {
      const a = touches.get(gesture.ids[0]);
      const b = touches.get(gesture.ids[1]);
      const extent = full();
      if (a === undefined || b === undefined || !extent) {
        return;
      }
      const { start } = gesture;
      const span = start.x1 - start.x0;
      const ratio = Math.abs(gesture.a - gesture.b) / Math.max(1, Math.abs(a - b));
      const leftCss = plot.left / plot.dpr;
      const anchor = start.x0 + (((gesture.a + gesture.b) / 2 - leftCss) / plotWidth()) * span;
      const nextSpan = span * ratio;
      const x0 = anchor - (((a + b) / 2 - leftCss) / plotWidth()) * nextSpan;
      setLive(clampView({ x0, x1: x0 + nextSpan }, extent));
    }
  };

  const onUp = (event: PointerEvent, cancelled: boolean) => {
    touches.delete(event.pointerId);
    const done = gesture;
    if (!done) {
      return;
    }
    if (done.kind === "brush" && event.pointerId === done.pointer) {
      gesture = null;
      setBrush(null);
      if (!cancelled && plot && Math.abs(done.to - done.from) >= DRAG) {
        const a = valueAt(plot, Math.min(done.from, done.to));
        const b = valueAt(plot, Math.max(done.from, done.to));
        const extent = full();
        if (extent) {
          setView(clampView({ x0: Math.max(a, extent.x0), x1: Math.min(b, extent.x1) }, extent));
        }
      }
    } else if (done.kind === "pan" && event.pointerId === done.pointer) {
      gesture = null;
      const shown = live();
      setLive(undefined);
      if (done.moved && shown !== undefined && !cancelled) {
        setView(shown);
      } else if (!done.moved && plot && event.pointerType === "touch") {
        // A tap shows the readout at that point.
        point(valueAt(plot, done.startX));
      }
    } else if (done.kind === "pinch" && done.ids.includes(event.pointerId)) {
      const shown = live();
      setLive(undefined);
      if (shown !== undefined && !cancelled) {
        setView(shown);
      }
      gesture = null;
      // The finger still down keeps panning from where it is.
      const [rest] = [...touches.entries()];
      if (rest) {
        startPan(rest[0], rest[1]);
      }
    }
  };

  const bindCanvas = (element: HTMLCanvasElement) => {
    canvas = element;
    // Ctrl+wheel and trackpad pinch zoom; a plain wheel still scrolls the page.
    element.addEventListener(
      "wheel",
      (event) => {
        if (!(event.ctrlKey || event.metaKey) || !plot) {
          return;
        }
        event.preventDefault();
        zoom(Math.exp(event.deltaY * 0.002), valueAt(plot, cssX(event)));
      },
      { passive: false },
    );
  };

  const readoutAt = (x: number | null) => {
    const shown = view();
    if (x === null || !shown) {
      return null;
    }
    const step = xStep(axis(), shown.x1 - shown.x0, Math.max(1, size().width - MARGIN.left));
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
          color: series.color ?? index + 1,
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
    const at = pointed ?? shared[0]()?.x ?? (shown.x0 + shown.x1) / 2;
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

  const readoutLeft = () => {
    const shown = readout();
    if (!shown || !plot) {
      return "0px";
    }
    const x = positionOf(plot, shown.x);
    // Flip to the left of the crosshair past the middle, so it never leaves the chart.
    return x > size().width / 2 ? `calc(${x - 8}px - 100%)` : `${x + 8}px`;
  };

  return (
    <div class={styles.chart}>
      <canvas
        ref={bindCanvas}
        // No ARIA widget fits a chart; application is the role for custom keyboard controls.
        // oxlint-disable-next-line jsx-a11y/no-interactive-element-to-noninteractive-role
        role="application"
        aria-roledescription="chart"
        aria-label={props.label}
        aria-describedby={describedBy}
        tabindex="0"
        class={styles.canvas}
        data-zoomed={committed() ? "" : undefined}
        onPointerDown={onDown}
        onPointerMove={onMove}
        onPointerUp={(event) => onUp(event, false)}
        onPointerCancel={(event) => onUp(event, true)}
        onPointerLeave={(event) => {
          if (!gesture && event.pointerType !== "touch") {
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
          <div class={styles.readout} style={{ left: readoutLeft() }} aria-hidden="true">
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
