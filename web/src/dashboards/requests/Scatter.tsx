import { createMemo, createSignal, For, onSettled, Show } from "solid-js";

import {
  type Brush,
  clock,
  fraction,
  instant,
  type RequestRow,
  scale,
  spike,
  type WindowNs,
} from "./overview";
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
  brush: Brush | null;
  chosen: RequestRow | undefined;
  select: (brush: Brush | null) => void;
  open: (row: RequestRow) => void;
}) {
  let plot: HTMLDivElement | undefined;
  const [width, resize] = createSignal(0);
  const height = () => (width() < 410 ? 155 : 188);
  onSettled(() => {
    if (!plot) return;
    const observer = new ResizeObserver(() => resize(plot?.clientWidth ?? 0));
    observer.observe(plot);
    return () => observer.disconnect();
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
  const [drag, move] = createSignal<{ start: Point; end: Point }>();
  function pointer(event: PointerEvent): Point {
    const box = (event.currentTarget as HTMLElement).getBoundingClientRect();
    return {
      x: Math.max(0, Math.min(width(), event.clientX - box.left)),
      y: Math.max(0, Math.min(height(), event.clientY - box.top)),
    };
  }
  function nearest({ x, y }: Point) {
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
  function finish(event: PointerEvent) {
    const start = drag()?.start;
    if (!start || !event.isPrimary || !width()) return;
    move();
    const { x, y } = pointer(event);
    if (Math.abs(x - start.x) < 8) {
      const hit = nearest({ x, y });
      if (hit) props.open(hit.row);
      return;
    }
    const from = instant(Math.min(x, start.x) / width(), props.window);
    const to = instant(Math.max(x, start.x) / width(), props.window);
    const timeOnly = Math.abs(y - start.y) < 8;
    const low = timeOnly ? 0 : Math.floor(axis().value(Math.max(y, start.y) / height()));
    const high = timeOnly
      ? Number.MAX_VALUE
      : Math.ceil(axis().value(Math.min(y, start.y) / height()));
    if (to > from)
      props.select({
        from,
        to,
        low: Math.max(props.brush?.low ?? 0, low),
        high: Math.min(props.brush?.high ?? Number.MAX_VALUE, high),
      });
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
        onPointerDown={(e) => {
          if (!e.isPrimary || e.button !== 0) return;
          e.currentTarget.setPointerCapture(e.pointerId);
          show();
          const start = pointer(e);
          move({ start, end: start });
        }}
        onPointerMove={(e) => {
          if (!e.isPrimary) return;
          const start = drag()?.start;
          const end = pointer(e);
          if (start) move({ start, end });
          else show(nearest(end));
        }}
        onPointerLeave={() => show()}
        onPointerCancel={() => move()}
        onLostPointerCapture={() => move()}
        onPointerUp={finish}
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
                {clock(p().row.ts, 12)} UTC · {p().row.status} · {p().row.service}
              </small>
            </div>
          )}
        </Show>
        <Show when={drag()}>
          {(d) => (
            <div
              class={styles.brush}
              style={{
                left: `${Math.min(d().start.x, d().end.x)}px`,
                top: `${Math.min(d().start.y, d().end.y)}px`,
                width: `${Math.abs(d().start.x - d().end.x)}px`,
                height: `${Math.abs(d().start.y - d().end.y)}px`,
              }}
            />
          )}
        </Show>
      </div>
      <div class={styles.row}>
        <Show
          when={props.brush}
          fallback={
            <>
              <span>UTC · Drag to zoom or click a dot.</span>
              <Show when={props.rows.length}>
                <button type="button" onClick={() => props.select(spike(props.rows, props.window))}>
                  Zoom to spike
                </button>
              </Show>
            </>
          }
        >
          {(b) => (
            <>
              <span>
                {clock(b().from)}–{clock(b().to)} UTC
                {b().high === Number.MAX_VALUE
                  ? ""
                  : ` · ${duration(b().low)} to ${duration(b().high)}`}
              </span>
              <button type="button" onClick={() => props.select(null)}>
                Clear selection
              </button>
            </>
          )}
        </Show>
      </div>
    </section>
  );
}
