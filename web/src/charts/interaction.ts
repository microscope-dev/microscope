import { createMemo, createSignal } from "solid-js";

import type { View } from "./timeseries";

/** Drags shorter than this, in CSS pixels, are clicks or taps. */
const DRAG = 4;

type Gesture =
  | { kind: "brush"; pointer: number; from: number; to: number }
  | { kind: "pan"; pointer: number; startX: number; start: View; moved: boolean }
  | { kind: "pinch"; start: View; a: number; b: number; ids: [number, number] };

/** Keeps a window inside the full range; null when it covers all of it. */
export function clampView(view: View, full: View): View | null {
  const fullSpan = full.x1 - full.x0;
  const span = Math.min(Math.max(view.x1 - view.x0, fullSpan * 1e-6), fullSpan);
  if (span >= fullSpan * (1 - 1e-9)) {
    return null;
  }
  const x0 = Math.min(Math.max(view.x0, full.x0), full.x1 - span);
  return { x0, x1: x0 + span };
}

export interface XZoomOptions {
  /** Everything there is to show, or null when there is no data. */
  full: () => View | null;
  /** The committed window; pass with onView to keep it in the URL. */
  view?: () => View | null | undefined;
  onView?: () => ((view: View | null) => void) | undefined;
  /** Where the plot area sits inside the element, in CSS pixels. */
  plotLeft: () => number;
  plotWidth: () => number;
  /** The data x under the pointer, or null when it leaves. Taps report here too. */
  onHover: (x: number | null) => void;
  /** Called with a brushed range instead of zooming to it. */
  onBrush?: () => ((range: View) => void) | undefined;
}

/**
 * Shared x-axis zoom for charts: drag to brush, Ctrl+wheel or pinch to zoom, Shift+drag or one
 * finger to pan, and a tap to point. A pan or pinch shows live and commits when it ends, so a
 * URL-backed view writes history once per gesture, not once per frame.
 */
export function createXZoom(options: XZoomOptions) {
  const [own, setOwn] = createSignal<View | null>(null);
  const [live, setLive] = createSignal<View | null | undefined>();
  const [brush, setBrush] = createSignal<readonly [number, number] | null>(null);
  const committed = () => (options.onView?.() ? (options.view?.() ?? null) : own());
  const setView = (next: View | null) => {
    const onView = options.onView?.();
    if (onView) {
      onView(next);
    } else {
      setOwn(next);
    }
  };

  const view = createMemo((): View | null => {
    const extent = options.full();
    if (!extent) {
      return null;
    }
    const chosen = live();
    const shown = chosen === undefined ? committed() : chosen;
    return shown ? (clampView(shown, extent) ?? extent) : extent;
  });

  const valueAt = (cssX: number) => {
    const shown = view();
    return shown
      ? shown.x0 +
          ((cssX - options.plotLeft()) / Math.max(1, options.plotWidth())) * (shown.x1 - shown.x0)
      : 0;
  };
  const inside = (cssX: number) =>
    cssX >= options.plotLeft() && cssX <= options.plotLeft() + options.plotWidth();

  const zoom = (factor: number, anchor: number) => {
    const shown = view();
    const extent = options.full();
    if (shown && extent) {
      setView(
        clampView(
          { x0: anchor - (anchor - shown.x0) * factor, x1: anchor + (shown.x1 - anchor) * factor },
          extent,
        ),
      );
    }
  };

  const shift = (start: View, pixels: number): View | null => {
    const extent = options.full();
    if (!extent) {
      return null;
    }
    const delta = (-pixels / Math.max(1, options.plotWidth())) * (start.x1 - start.x0);
    return clampView({ x0: start.x0 + delta, x1: start.x1 + delta }, extent);
  };

  let element: HTMLElement | undefined;
  let gesture: Gesture | null = null;
  const touches = new Map<number, number>();
  const cssX = (event: MouseEvent) => event.clientX - (element?.getBoundingClientRect().left ?? 0);

  const startPan = (pointer: number, x: number) => {
    const start = view();
    gesture = start ? { kind: "pan", pointer, startX: x, start, moved: false } : null;
  };

  const onPointerDown = (event: PointerEvent) => {
    const x = cssX(event);
    try {
      element?.setPointerCapture(event.pointerId);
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
    } else if (event.button === 0 && inside(x)) {
      // Brushes start on the plot, not in the label gutter.
      gesture = { kind: "brush", pointer: event.pointerId, from: x, to: x };
    }
  };

  const onPointerMove = (event: PointerEvent) => {
    const x = cssX(event);
    if (event.pointerType === "touch") {
      touches.set(event.pointerId, x);
    }
    if (!gesture) {
      if (event.pointerType !== "touch") {
        options.onHover(inside(x) ? valueAt(x) : null);
      }
      return;
    }
    if (gesture.kind === "brush" && event.pointerId === gesture.pointer) {
      // Dragging past either edge stops at the edge.
      gesture.to = Math.min(
        Math.max(x, options.plotLeft()),
        options.plotLeft() + options.plotWidth(),
      );
      setBrush(Math.abs(gesture.to - gesture.from) >= DRAG ? [gesture.from, gesture.to] : null);
      options.onHover(valueAt(x));
    } else if (gesture.kind === "pan" && event.pointerId === gesture.pointer) {
      gesture.moved ||= Math.abs(x - gesture.startX) >= DRAG;
      if (gesture.moved) {
        setLive(shift(gesture.start, x - gesture.startX));
      }
    } else if (gesture.kind === "pinch") {
      const a = touches.get(gesture.ids[0]);
      const b = touches.get(gesture.ids[1]);
      const extent = options.full();
      if (a === undefined || b === undefined || !extent) {
        return;
      }
      const { start } = gesture;
      const span = start.x1 - start.x0;
      const width = Math.max(1, options.plotWidth());
      const ratio = Math.abs(gesture.a - gesture.b) / Math.max(1, Math.abs(a - b));
      const anchor = start.x0 + (((gesture.a + gesture.b) / 2 - options.plotLeft()) / width) * span;
      const nextSpan = span * ratio;
      const x0 = anchor - (((a + b) / 2 - options.plotLeft()) / width) * nextSpan;
      setLive(clampView({ x0, x1: x0 + nextSpan }, extent));
    }
  };

  const end = (event: PointerEvent, cancelled: boolean) => {
    touches.delete(event.pointerId);
    const done = gesture;
    if (!done) {
      return;
    }
    if (done.kind === "brush" && event.pointerId === done.pointer) {
      gesture = null;
      setBrush(null);
      const extent = options.full();
      if (!cancelled && extent && Math.abs(done.to - done.from) >= DRAG) {
        const range = {
          x0: Math.max(valueAt(Math.min(done.from, done.to)), extent.x0),
          x1: Math.min(valueAt(Math.max(done.from, done.to)), extent.x1),
        };
        const onBrush = options.onBrush?.();
        if (range.x1 <= range.x0) {
          return;
        }
        if (onBrush) {
          onBrush(range);
        } else {
          setView(clampView(range, extent));
        }
      }
    } else if (done.kind === "pan" && event.pointerId === done.pointer) {
      gesture = null;
      const shown = live();
      setLive(undefined);
      if (done.moved && shown !== undefined && !cancelled) {
        setView(shown);
      } else if (!done.moved && event.pointerType === "touch") {
        options.onHover(valueAt(done.startX));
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

  /** Binds an element's wheel listener, which must not be passive to stop the page zooming. */
  const bind = (target: HTMLElement) => {
    element = target;
    target.addEventListener(
      "wheel",
      (event) => {
        // A plain wheel still scrolls the page; Ctrl+wheel and trackpad pinch zoom.
        if (event.ctrlKey || event.metaKey) {
          event.preventDefault();
          zoom(Math.exp(event.deltaY * 0.002), valueAt(cssX(event)));
        }
      },
      { passive: false },
    );
  };

  return {
    view,
    committed,
    setView,
    zoom,
    brush,
    valueAt,
    bind,
    active: () => gesture !== null,
    handlers: {
      onPointerDown,
      onPointerMove,
      onPointerUp: (event: PointerEvent) => end(event, false),
      onPointerCancel: (event: PointerEvent) => end(event, true),
    },
  };
}
