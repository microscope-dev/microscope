import { createSignal, onSettled } from "solid-js";

import styles from "./trace.module.css";

/** A column whose width a `Divider` changes. All sizes are in pixels. */
export interface Column {
  /** Where to keep the width: this browser, not the account, since it depends on the screen. */
  key: string;
  /** The side of the area the column is on. */
  side: "left" | "right";
  /** Its width until someone chooses one, given the area's. */
  usual: (total: number) => number;
  /** The least room for the column, and for what is beside it. */
  least: number;
  beside: number;
}

export function createColumn(column: Column, area: () => HTMLElement | undefined) {
  const { key, side, usual, least, beside } = column;
  const [wanted, setWanted] = createSignal<number | null>(cached(key));
  const [total, setTotal] = createSignal(0);
  const fit = (width: number) =>
    total() > 0 ? Math.max(least, Math.min(total() - beside, width)) : Math.max(least, width);
  const width = () => fit(wanted() ?? usual(total()));

  onSettled(() => {
    const element = area();
    if (!element) return;
    setTotal(element.clientWidth);
    const observer = new ResizeObserver(() => setTotal(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  });

  return {
    side,
    /** A smaller window narrows the column without forgetting the width chosen. */
    width,
    /** Where the divider is, in percent from the left. */
    at() {
      const share = total() > 0 ? (100 * width()) / total() : 0;
      return Math.round(side === "left" ? share : 100 - share);
    },
    set: (next: number) => setWanted(fit(next)),
    save(next: number | null) {
      setWanted(next);
      try {
        if (next === null) localStorage.removeItem(key);
        else localStorage.setItem(key, String(Math.round(next)));
      } catch {
        // Storage can be disabled; the width lasts for this page only.
      }
    },
    fit,
  };
}

function cached(key: string): number | null {
  try {
    return Number(localStorage.getItem(key)) || null;
  } catch {
    // Storage can be disabled; the column starts at its usual width.
    return null;
  }
}

export function Divider(props: {
  label: string;
  class: string | undefined;
  column: ReturnType<typeof createColumn>;
}) {
  const { column } = props;
  const wider = column.side === "left" ? 1 : -1;
  let drag: { from: number; width: number } | null = null;

  function release() {
    if (!drag) return;
    drag = null;
    column.save(column.width());
  }
  function press(event: KeyboardEvent) {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    const step = (event.key === "ArrowRight" ? wider : -wider) * (event.shiftKey ? 100 : 20);
    column.save(column.fit(column.width() + step));
  }
  return (
    <div
      role="separator"
      tabindex="0"
      aria-label={props.label}
      aria-orientation="vertical"
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={column.at()}
      class={[styles.divider, props.class]}
      onPointerDown={(event) => {
        if (event.button !== 0) return;
        event.preventDefault();
        event.currentTarget.setPointerCapture(event.pointerId);
        drag = { from: event.clientX, width: column.width() };
      }}
      onPointerMove={(event) => {
        if (drag) column.set(drag.width + wider * (event.clientX - drag.from));
      }}
      onPointerUp={release}
      onPointerCancel={release}
      onDblClick={() => column.save(null)}
      onKeyDown={press}
    />
  );
}
