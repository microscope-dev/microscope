import { createEffect, createMemo, createSignal, onSettled, Show } from "solid-js";

import { uniqueId } from "../../ui/focus";
import { devicePixelRatioNow, fit } from "../canvas";
import { createXZoom } from "../interaction";
import { formatTime, timeStep } from "../scale";
import { chartColors, themeVersion } from "../theme";
import type { View } from "../timeseries";
import { extentOfLanes, type Lane } from "./data";
import { AXIS, drawTimeline, gutterFor, hitTimeline, laneAt, laneTops } from "./render";

import styles from "../charts.module.css";

export interface TimelineProps {
  label: string;
  lanes: readonly Lane[];
  /** Pass with onView to keep the zoom in the URL. */
  view?: View | null;
  onView?: (view: View | null) => void;
  /** A brushed range that filters linked views; drag sets it, Escape clears it. */
  selection?: View | null;
  onSelect?: (range: View | null) => void;
  rowHeight?: number;
}

const formatDuration = (ms: number) =>
  ms >= 1000 ? `${Number((ms / 1000).toPrecision(3))}s` : `${Number(ms.toPrecision(3))}ms`;

/**
 * Canvas2D multi-lane timeline: threads, off-CPU, zones, syscalls. Each lane stacks nested
 * spans in rows, and spans too thin to see merge into one block per pixel run. Drag brushes a
 * selection (or zooms, without onSelect), Ctrl+wheel and pinch zoom, Shift+drag pans.
 */
export function Timeline(props: TimelineProps) {
  const describedBy = uniqueId("timeline-help");
  const rowHeight = () => props.rowHeight ?? 18;
  const full = createMemo(() => extentOfLanes(props.lanes));
  const [size, setSize] = createSignal({ width: 0, height: 0 });
  const [scroll, setScroll] = createSignal(0);
  const [hover, setHover] = createSignal<{ lane: number; span: number } | null>(null);
  // A lane whose label the pointer is on, since a narrow gutter cuts long labels short.
  const [labelHover, setLabelHover] = createSignal(-1);
  const [pointer, setPointer] = createSignal({ x: 0, y: 0 });

  const zoomer = createXZoom({
    full,
    view: () => props.view,
    onView: () => props.onView,
    plotLeft: () => gutterFor(size().width),
    plotWidth: () => Math.max(1, size().width - gutterFor(size().width)),
    onHover: () => {},
    onBrush: () => props.onSelect,
  });

  let canvas: HTMLCanvasElement | undefined;
  let scroller: HTMLDivElement | undefined;
  let pending = 0;

  const draw = () => {
    pending = 0;
    const view = zoomer.view();
    const { width, height } = size();
    if (!canvas || !view || width === 0 || height === 0) {
      return;
    }
    const dpr = devicePixelRatioNow();
    const ctx = fit(canvas, width, height, dpr);
    if (!ctx) {
      return;
    }
    drawTimeline(ctx, {
      width: canvas.width,
      height: canvas.height,
      dpr,
      lanes: props.lanes,
      view,
      rowHeight: rowHeight(),
      scroll: scroll(),
      colors: chartColors(),
      selection: props.selection,
      brush: zoomer.brush(),
      hover: hover(),
    });
    canvas.dataset.drawn = String(Number(canvas.dataset.drawn ?? 0) + 1);
  };

  createEffect(
    () =>
      [
        zoomer.view(),
        zoomer.brush(),
        size(),
        scroll(),
        hover(),
        props.lanes,
        props.selection,
        themeVersion(),
      ] as const,
    () => {
      if (pending === 0) {
        pending = requestAnimationFrame(draw);
      }
    },
  );

  onSettled(() => {
    const element = scroller;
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
    };
  });

  const onMove = (event: PointerEvent) => {
    zoomer.handlers.onPointerMove(event);
    const view = zoomer.view();
    const box = canvas?.getBoundingClientRect();
    if (!view || !box || zoomer.active()) {
      return;
    }
    const x = event.clientX - box.left;
    const y = event.clientY - box.top;
    setPointer({ x, y });
    setHover(hitTimeline(props.lanes, view, size().width, rowHeight(), scroll(), x, y));
    setLabelHover(x < gutterFor(size().width) ? laneAt(props.lanes, rowHeight(), scroll(), y) : -1);
  };

  const tooltip = createMemo(() => {
    const named = props.lanes[labelHover()];
    if (named) {
      return { name: named.label, detail: "Lane" };
    }
    const hit = hover();
    const lane = hit ? props.lanes[hit.lane] : undefined;
    const view = zoomer.view();
    if (!hit || !lane || !view) {
      return null;
    }
    const start = lane.start[hit.span] ?? 0;
    const end = lane.end[hit.span] ?? 0;
    const step = Math.min(1000, timeStep(view.x1 - view.x0, 8));
    return {
      name: lane.names[lane.name[hit.span] ?? 0] ?? "",
      detail: `${lane.label} · ${formatTime(start, step)} · ${formatDuration(end - start)}`,
    };
  });

  const onKey = (event: KeyboardEvent) => {
    const view = zoomer.view();
    if (!view) {
      return;
    }
    const middle = (view.x0 + view.x1) / 2;
    const span = view.x1 - view.x0;
    let handled = true;
    if (event.key === "+" || event.key === "=") {
      zoomer.zoom(0.5, middle);
    } else if (event.key === "-") {
      zoomer.zoom(2, middle);
    } else if (event.key === "0") {
      zoomer.setView(null);
    } else if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
      const shift = (event.key === "ArrowLeft" ? -span : span) / 10;
      zoomer.setView({ x0: view.x0 + shift, x1: view.x1 + shift });
    } else if (event.key === "Escape" && props.selection) {
      props.onSelect?.(null);
    } else {
      handled = false;
    }
    if (handled) {
      event.preventDefault();
    }
  };

  return (
    <div class={styles.chart}>
      <div
        ref={(element) => {
          scroller = element;
        }}
        class={styles.lanes}
        onScroll={(event) => setScroll(event.currentTarget.scrollTop)}
      >
        <div style={{ height: `${laneTops(props.lanes, rowHeight()).height}px` }}>
          <canvas
            ref={(element) => {
              canvas = element;
              zoomer.bind(element);
            }}
            // No ARIA widget fits a timeline; application is the role for custom keyboard controls.
            // oxlint-disable-next-line jsx-a11y/no-interactive-element-to-noninteractive-role
            role="application"
            aria-roledescription="timeline"
            aria-label={props.label}
            aria-describedby={describedBy}
            tabindex="0"
            class={styles.sticky}
            style={{ height: `${size().height}px` }}
            data-zoomed={zoomer.committed() ? "" : undefined}
            {...zoomer.handlers}
            onPointerMove={onMove}
            onPointerLeave={() => {
              setHover(null);
              setLabelHover(-1);
            }}
            onDblClick={() => zoomer.setView(null)}
            onKeyDown={onKey}
          />
        </div>
      </div>
      <p id={describedBy} class="visually-hidden">
        {`${props.lanes.length} lanes: ${props.lanes.map((lane) => lane.label).join(", ")}. Plus and minus zoom, arrows pan, 0 resets, Escape clears the selection.`}
      </p>
      <Show when={tooltip()}>
        {(tip) => (
          <div
            class={styles.readout}
            aria-hidden="true"
            style={{
              left: `${Math.min(pointer().x + 12, Math.max(0, size().width - 200))}px`,
              top: `${Math.min(pointer().y + 16, Math.max(AXIS, size().height - 48))}px`,
            }}
          >
            <div class={styles.readoutLabel}>{tip().name}</div>
            <div class={styles.readoutTitle}>{tip().detail}</div>
          </div>
        )}
      </Show>
    </div>
  );
}
