import { createSignal, onSettled } from "solid-js";

import styles from "./trace.module.css";

// Kept in this browser rather than the account, since it depends on the screen.
const KEY = "microscope-trace-panel";
const USUAL = 370;
/** The least room for the panel, and for what is beside it, in pixels. */
const PANEL = 300;
const BESIDE = 420;

function cached(): number {
  try {
    return Number(localStorage.getItem(KEY)) || USUAL;
  } catch {
    // Storage can be disabled; the panel starts at its usual width.
    return USUAL;
  }
}

/** The width of the panel at the right of `area`, which a `Divider` changes. */
export function createPanelWidth(area: () => HTMLElement | undefined) {
  const [wanted, setWanted] = createSignal(cached());
  const [total, setTotal] = createSignal(0);
  const fit = (width: number) => Math.max(PANEL, Math.min(total() - BESIDE, width));

  onSettled(() => {
    const element = area();
    if (!element) return;
    const observer = new ResizeObserver(() => setTotal(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  });

  return {
    /** In pixels. A smaller window narrows the panel without forgetting the width chosen. */
    width: () => fit(wanted()),
    /** How much of the area is left of the panel, in percent. */
    beside: () => (total() > 0 ? Math.round(100 - (100 * fit(wanted())) / total()) : 0),
    set: (width: number) => setWanted(fit(width)),
    reset: () => setWanted(USUAL),
    save(width: number) {
      try {
        localStorage.setItem(KEY, String(Math.round(width)));
      } catch {
        // Storage can be disabled; the width lasts for this page only.
      }
    },
  };
}

export function Divider(props: { panel: ReturnType<typeof createPanelWidth> }) {
  const { panel } = props;
  let drag: { from: number; width: number } | null = null;

  function release() {
    if (!drag) return;
    drag = null;
    panel.save(panel.width());
  }
  function press(event: KeyboardEvent) {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    const step = event.shiftKey ? 100 : 20;
    panel.save(panel.set(panel.width() + (event.key === "ArrowLeft" ? step : -step)));
  }
  return (
    <div
      role="separator"
      tabindex="0"
      aria-label="Resize details"
      aria-orientation="vertical"
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={panel.beside()}
      class={styles.divider}
      onPointerDown={(event) => {
        if (event.button !== 0) return;
        event.preventDefault();
        event.currentTarget.setPointerCapture(event.pointerId);
        drag = { from: event.clientX, width: panel.width() };
      }}
      onPointerMove={(event) => {
        if (drag) panel.set(drag.width + drag.from - event.clientX);
      }}
      onPointerUp={release}
      onPointerCancel={release}
      onDblClick={() => panel.save(panel.reset())}
      onKeyDown={press}
    />
  );
}
