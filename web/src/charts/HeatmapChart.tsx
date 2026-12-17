import { createEffect, createMemo, createSignal, onSettled, Show } from "solid-js";

import { uniqueId } from "../ui/focus";
import { devicePixelRatioNow, fit } from "./canvas";
import { drawHeatmap, type HeatGrid, hitHeatmap } from "./heatmap";
import { formatNumber, formatTime } from "./scale";
import { chartColors, themeVersion } from "./theme";

import styles from "./charts.module.css";

export interface HeatmapProps {
  label: string;
  grid: HeatGrid;
  log?: boolean;
  /** Called when a cell is clicked or chosen with Enter, such as an outlier machine. */
  onPick?: (cell: { row: number; col: number }) => void;
  format?: (value: number) => string;
}

/**
 * A latency or machine heatmap. Hover or arrow keys show a cell's value, and click or Enter
 * picks it. Values announce through a live region, since a canvas has no text.
 */
export function Heatmap(props: HeatmapProps) {
  const describedBy = uniqueId("heatmap-help");
  const [size, setSize] = createSignal({ width: 0, height: 0 });
  const [hover, setHover] = createSignal<{ row: number; col: number } | null>(null);
  const [pointer, setPointer] = createSignal({ x: 0, y: 0 });
  const [said, setSaid] = createSignal("");
  let canvas: HTMLCanvasElement | undefined;
  let pending = 0;
  let cursor: { row: number; col: number } | null = null;

  const draw = () => {
    pending = 0;
    const { width, height } = size();
    if (!canvas || width === 0 || height === 0) {
      return;
    }
    const dpr = devicePixelRatioNow();
    const ctx = fit(canvas, width, height, dpr);
    if (!ctx) {
      return;
    }
    drawHeatmap(ctx, {
      width: canvas.width,
      height: canvas.height,
      dpr,
      grid: props.grid,
      colors: chartColors(),
      log: props.log ?? false,
      hover: hover(),
    });
    canvas.dataset.drawn = String(Number(canvas.dataset.drawn ?? 0) + 1);
  };

  createEffect(
    () => [props.grid, props.log, size(), hover(), themeVersion()] as const,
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
    };
  });

  const describe = (cell: { row: number; col: number }) => {
    const { grid } = props;
    const value = grid.values[cell.row * grid.cols + cell.col] ?? Number.NaN;
    const time = formatTime(grid.x0 + cell.col * grid.step, Math.min(grid.step, 1000));
    const shown = Number.isNaN(value) ? "no data" : (props.format ?? formatNumber)(value);
    return { title: `${grid.rowLabels[cell.row] ?? ""} at ${time}`, value: shown };
  };

  const point = (cell: { row: number; col: number } | null) => {
    cursor = cell;
    setHover(cell);
    if (cell) {
      const text = describe(cell);
      setSaid(`${text.title}: ${text.value}`);
    }
  };

  const at = (event: MouseEvent) => {
    const box = canvas?.getBoundingClientRect();
    return box
      ? hitHeatmap(
          props.grid,
          size().width,
          size().height,
          event.clientX - box.left,
          event.clientY - box.top,
        )
      : null;
  };

  const onKey = (event: KeyboardEvent) => {
    const { rows, cols } = props.grid;
    if (rows === 0 || cols === 0) {
      return;
    }
    const current = cursor ?? { row: 0, col: 0 };
    const moves: Record<string, [number, number]> = {
      ArrowUp: [-1, 0],
      ArrowDown: [1, 0],
      ArrowLeft: [0, -1],
      ArrowRight: [0, 1],
    };
    const move = moves[event.key];
    if (move) {
      event.preventDefault();
      point({
        row: Math.max(0, Math.min(rows - 1, current.row + (cursor ? move[0] : 0))),
        col: Math.max(0, Math.min(cols - 1, current.col + (cursor ? move[1] : 0))),
      });
    } else if (event.key === "Enter" && cursor) {
      event.preventDefault();
      props.onPick?.(cursor);
    }
  };

  const tip = createMemo(() => {
    const cell = hover();
    return cell ? describe(cell) : null;
  });

  return (
    <div class={styles.chart}>
      <canvas
        ref={(element) => {
          canvas = element;
        }}
        // No ARIA widget fits a heatmap; application is the role for custom keyboard controls.
        // oxlint-disable-next-line jsx-a11y/no-interactive-element-to-noninteractive-role
        role="application"
        aria-roledescription="heatmap"
        aria-label={props.label}
        aria-describedby={describedBy}
        tabindex="0"
        class={styles.canvas}
        style={{ cursor: props.onPick ? "pointer" : "crosshair" }}
        onPointerMove={(event) => {
          const box = canvas?.getBoundingClientRect();
          setPointer({ x: event.clientX - (box?.left ?? 0), y: event.clientY - (box?.top ?? 0) });
          point(at(event));
        }}
        onPointerLeave={() => point(null)}
        onClick={(event) => {
          const cell = at(event);
          if (cell) {
            props.onPick?.(cell);
          }
        }}
        onKeyDown={onKey}
        onBlur={() => point(null)}
      />
      <p id={describedBy} class="visually-hidden">
        {`${props.grid.rows} rows by ${props.grid.cols} time buckets. Arrow keys move between cells${props.onPick ? ", Enter picks one" : ""}.`}
      </p>
      <p class="visually-hidden" aria-live="polite">
        {said()}
      </p>
      <Show when={tip()}>
        {(shown) => (
          <div
            class={styles.readout}
            aria-hidden="true"
            style={{
              left:
                pointer().x > size().width / 2
                  ? `calc(${pointer().x - 12}px - 100%)`
                  : `${pointer().x + 12}px`,
              top: `${Math.min(pointer().y + 12, Math.max(0, size().height - 48))}px`,
            }}
          >
            <div class={styles.readoutTitle}>{shown().title}</div>
            <div class={styles.readoutValue}>{shown().value}</div>
          </div>
        )}
      </Show>
    </div>
  );
}
