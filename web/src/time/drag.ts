import styles from "./drag.module.css";

/** An exact span of time, in nanoseconds since the epoch. */
export interface WindowNs {
  from: bigint;
  to: bigint;
}

/** Where a drag starts and ends across an element, as fractions of its width, in order. */
interface Drag {
  from: number;
  to: number;
}

/** Less than this is a shaky click. */
const THRESHOLD = 6;

const swallow = (click: MouseEvent) => click.stopImmediatePropagation();

/**
 * Lets someone drag sideways across an element. Escape cancels, and a finger can still scroll
 * the page up and down. The click that ends a drag does not reach the element's own handlers.
 */
function watchDrag(
  element: HTMLElement,
  on: { move: (drag: Drag | null) => void; done: (drag: Drag) => void },
  signal: AbortSignal,
): void {
  let start: { pointer: number; x: number; at: number } | null = null;
  let current: Drag | null = null;

  const fraction = (event: PointerEvent) => {
    const box = element.getBoundingClientRect();
    return Math.min(1, Math.max(0, (event.clientX - box.left) / box.width));
  };
  const stop = () => {
    start = null;
    if (current) {
      current = null;
      on.move(null);
    }
  };

  element.style.touchAction = "pan-y";
  element.style.userSelect = "none";
  element.addEventListener(
    "pointerdown",
    (event) => {
      if (event.isPrimary && event.button === 0) {
        start = { pointer: event.pointerId, x: event.clientX, at: fraction(event) };
      }
    },
    { signal },
  );
  element.addEventListener(
    "pointermove",
    (event) => {
      if (start?.pointer !== event.pointerId) {
        return;
      }
      if (!current) {
        if (Math.abs(event.clientX - start.x) < THRESHOLD) {
          return;
        }
        element.setPointerCapture(event.pointerId);
      }
      const at = fraction(event);
      current = { from: Math.min(start.at, at), to: Math.max(start.at, at) };
      on.move(current);
    },
    { signal },
  );
  element.addEventListener(
    "pointerup",
    (event) => {
      if (start?.pointer !== event.pointerId) {
        return;
      }
      const drag = current;
      stop();
      if (!drag) {
        return;
      }
      element.addEventListener("click", swallow, { capture: true });
      setTimeout(() => element.removeEventListener("click", swallow, { capture: true }));
      if (drag.to > drag.from) {
        on.done(drag);
      }
    },
    { signal },
  );
  element.addEventListener("pointercancel", stop, { signal });
  element.addEventListener("lostpointercapture", stop, { signal });
  window.addEventListener(
    "keydown",
    (event) => {
      if (event.key === "Escape" && current) {
        event.stopImmediatePropagation();
        stop();
      }
    },
    { capture: true, signal },
  );
  signal.addEventListener("abort", stop);
}

/**
 * Lets someone drag over any chart of a page to zoom into that time, and double-click to zoom
 * out. The time under the drag is shaded on every chart.
 */
export function createTimeSelection(on: {
  select: (window: WindowNs) => void;
  widen: () => void;
  /** Runs when a drag ends, whether or not it selected anything. */
  settle?: () => void;
}) {
  const shades = new Set<(window: WindowNs | null) => void>();
  let dragging = false;
  return {
    dragging: () => dragging,
    /** `shown` is the time across the element's full width. */
    attach(element: HTMLElement, shown: () => WindowNs, signal: AbortSignal): void {
      const shade = document.createElement("div");
      shade.className = styles.shade ?? "";
      shade.hidden = true;
      element.append(shade);
      element.style.cursor = "crosshair";
      const paint = (window: WindowNs | null) => {
        shade.hidden = window === null;
        if (window) {
          const { from, to } = shown();
          const at = (ns: bigint) =>
            Math.min(1, Math.max(0, Number(ns - from) / Number(to - from)));
          shade.style.left = `${100 * at(window.from)}%`;
          shade.style.right = `${100 * (1 - at(window.to))}%`;
        }
      };
      shades.add(paint);
      signal.addEventListener("abort", () => shades.delete(paint));
      const over = (drag: Drag): WindowNs => {
        const { from, to } = shown();
        const length = Number(to - from);
        return {
          from: from + BigInt(Math.floor(drag.from * length)),
          to: from + BigInt(Math.ceil(drag.to * length)),
        };
      };
      watchDrag(
        element,
        {
          move: (drag) => {
            dragging = drag !== null;
            const window = drag && over(drag);
            for (const each of shades) {
              each(window);
            }
            if (!dragging) {
              on.settle?.();
            }
          },
          done: (drag) => on.select(over(drag)),
        },
        signal,
      );
      element.addEventListener("dblclick", () => on.widen(), { signal });
    },
  };
}

export type TimeSelection = ReturnType<typeof createTimeSelection>;
