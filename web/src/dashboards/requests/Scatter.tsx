import { createMemo, createSignal, For, onSettled, Show } from "solid-js";

import type { TimeSelection, WindowNs } from "../../time/drag";
import { clock, zoneName } from "../../time/zone";
import { fraction, instant, type RequestRow, scale, spike } from "./overview";
import { duration } from "./span";

import styles from "./requests.module.css";

interface Point {
  x: number;
  y: number;
}

export function Scatter(props: {
  rows: RequestRow[];
  log: boolean;
  window: WindowNs;
  chosen: RequestRow | undefined;
  selection: TimeSelection;
  zoom: (window: WindowNs) => void;
  open: (row: RequestRow) => void;
}) {
  let plot: HTMLDivElement | undefined;
  const [width, resize] = createSignal(0);
  const height = () => (width() < 410 ? 155 : 188);
  onSettled(() => {
    if (!plot) return;
    const observer = new ResizeObserver(() => resize(plot?.clientWidth ?? 0));
    observer.observe(plot);
    const controller = new AbortController();
    props.selection.attach(plot, () => props.window, controller.signal);
    plot.addEventListener("click", (event) => {
      const hit = nearest(event);
      if (hit) props.open(hit.row);
    });
    return () => {
      observer.disconnect();
      controller.abort();
    };
  });
  const axis = createMemo(() => scale(props.rows, props.log));
  const points = createMemo(() =>
    props.rows.map((row) => ({
      row,
      x: fraction(row.ts, props.window) * width(),
      y: axis().position(row.duration) * height(),
    })),
  );
  // Batched paths avoid mounting a DOM node per request. Round line caps draw the dots.
  const paths = createMemo(() => {
    let ok = "";
    let errors = "";
    let other = "";
    for (const { x, y, row } of points()) {
      const move = `M${x.toFixed(2)} ${y.toFixed(2)}`;
      if (row.outcome === "error") errors += `${move}m0 -5l5 5 -5 5 -5 -5z`;
      else if (row.outcome === "other") other += `${move}h0.01`;
      else ok += `${move}h0.01`;
    }
    return { ok, errors, other };
  });
  const chosen = createMemo(() => props.chosen && points().find((p) => p.row === props.chosen));
  const times = createMemo(() => {
    const { from, to } = props.window;
    const digits = to - from < 6000000000n ? 12 : to - from < 360000000000n ? 8 : 5;
    const n = Math.max(1, Math.min(width() < 410 ? 3 : 5, Math.floor(width() / (digits * 8 + 12))));
    return Array.from({ length: n + 1 }, (_, i) => clock(instant(i / n, props.window), digits));
  });
  const [hover, show] = createSignal<Point & { row: RequestRow }>();
  function nearest(event: MouseEvent) {
    const box = plot?.getBoundingClientRect();
    const x = event.clientX - (box?.left ?? 0);
    const y = event.clientY - (box?.top ?? 0);
    let best = 12 ** 2,
      found;
    for (const point of points()) {
      const distance = (point.x - x) ** 2 + (point.y - y) ** 2;
      if (distance < best || (distance === best && point.row.outcome === "error")) {
        best = distance;
        found = point;
      }
    }
    return found;
  }
  return (
    <section class={styles.card}>
      <div class={styles.row}>
        <h2>Request duration</h2>
        <small class={styles.push}>
          <span class={styles.blue}>●</span> Success　<span class={styles.red}>◆</span> Error
          <Show when={paths().other}>　● Other</Show>
        </small>
      </div>
      <div
        class={styles.plot}
        style={{ height: `${height()}px`, cursor: hover() ? "pointer" : "crosshair" }}
        ref={(el) => {
          plot = el;
        }}
        role="img"
        aria-label="Request durations. Use the matching requests below for keyboard navigation."
        onPointerMove={(e) => show(e.buttons ? undefined : nearest(e))}
        onPointerLeave={() => show()}
      >
        <For each={[0, 0.25, 0.5, 0.75, 1]}>
          {(y) => (
            <div class={styles.tick} style={{ top: `${y * 100}%` }}>
              <span>{duration(axis().value(y))}</span>
            </div>
          )}
        </For>
        <div class={styles.times}>
          <For each={times()}>{(time) => <span>{time}</span>}</For>
        </div>
        <svg width="100%" height="100%" overflow="visible">
          <path
            d={paths().other}
            fill="none"
            stroke="var(--ink-muted)"
            stroke-width="6.2"
            stroke-linecap="round"
            opacity=".78"
          />
          <path
            d={paths().ok}
            fill="none"
            stroke="var(--accent)"
            stroke-width="6.2"
            stroke-linecap="round"
            opacity=".78"
          />
          <path d={paths().errors} fill="var(--status-err)" />
          <Show when={hover() ?? chosen()}>
            {(p) => <circle cx={p().x} cy={p().y} r="7" fill="none" stroke="var(--ink-primary)" />}
          </Show>
        </svg>
        <Show when={hover()}>
          {(p) => (
            <div
              role="tooltip"
              class={styles.tip}
              style={{
                left: `${Math.max(0, Math.min(width() - 255, p().x + 9))}px`,
                top: `${p().y > 85 ? p().y - 78 : p().y + 10}px`,
              }}
            >
              <div>
                {p().row.name} · {duration(p().row.duration)}
              </div>
              <small>
                {clock(p().row.ts, 12)} {zoneName(p().row.ts)} · {p().row.status} ·{" "}
                {p().row.service}
              </small>
            </div>
          )}
        </Show>
      </div>
      <div class={styles.row}>
        <span>{zoneName(props.window.from)}</span>
        <Show when={props.rows.length}>
          <button type="button" onClick={() => props.zoom(spike(props.rows, props.window))}>
            Zoom to spike
          </button>
        </Show>
      </div>
    </section>
  );
}
