import { createEffect, createMemo, createSignal, onSettled, Show } from "solid-js";

import { themeVersion } from "../charts/theme";
import type { TimeSelection } from "../time/drag";
import { formatDurationNs, formatSignedValue, formatValue } from "../time/format";
import { exact, utc } from "../time/zone";
import { Button } from "../ui/Button";
import { type ControlValues, VisualControls } from "../visualize/Controls";
import { drawRows } from "../visualize/draw";
import { type Control, zonesFor } from "../visualize/protocol";
import type { Sandbox } from "../visualize/sandbox";
import type { Band, Visualization as Plot } from "../visualize/visualization";
import {
  type Cell,
  type Column,
  defaultPanelHeight,
  flatCell,
  markOf,
  type Result,
  type View,
} from "./model";
import { plugin, prepare, resolveVisualModule } from "./packages";
import { isFlame, rowHeight, scrollBlock } from "./packages/project";

import styles from "./board.module.css";

/** A cell as text, with nanosecond timestamps in ISO 8601 at full precision. */
export function cellText(column: Column, value: Cell | undefined) {
  return column.type === "timestamp" && /^\d{1,20}$/u.test(String(value))
    ? exact(BigInt(String(value)))
    : String(flatCell(value ?? "missing"));
}

function describe(data: Extract<Result, { kind: "rows" }>, index: number) {
  return (
    data.rows[index]
      ?.map((value, i) => {
        const column = data.columns[i];
        if (column?.type === "duration" && value !== null && Number.isFinite(Number(value))) {
          return `${column.name}: ${formatDurationNs(Number(value))}`;
        }
        const unit = column?.unit ?? "";
        const suffix = unit && value !== null && column?.type !== "timestamp" ? ` ${unit}` : "";
        return `${column?.name}: ${column ? cellText(column, value) : value}${suffix}`;
      })
      .join(", ") ?? ""
  );
}

function rowAt({ spans }: Band, x: number) {
  let lo = 0;
  let hi = spans.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if ((spans[mid]?.[1] ?? 0) <= x) lo = mid + 1;
    else hi = mid;
  }
  const span = spans[lo];
  return span && x >= span[0] ? span[2] : undefined;
}

export function createTimeCursor() {
  type Position = { source: HTMLElement; origin: bigint; offset: number };
  const panels = new Set<(position?: Position) => void>();
  let current: Position | undefined;
  function move(position?: Position) {
    current = position;
    for (const panel of panels) panel(position);
  }
  return (
    holder: HTMLElement,
    { timeAxis, bands, width }: Pick<Plot, "timeAxis" | "bands" | "width">,
    label: (i: number) => string,
    signal: AbortSignal,
    viewport: HTMLElement,
    start: number,
    viewportHeight: number,
  ) => {
    if (!timeAxis) return;
    const origin = BigInt(timeAxis.fromNs);
    const duration = Number(BigInt(timeAxis.toNs) - origin);
    const line = document.createElement("div");
    line.className = styles.cursor ?? "";
    line.setAttribute("aria-hidden", "true");
    const value = document.createElement("div");
    value.className = styles.readout ?? "";
    holder.append(line, value);
    function update(position?: Position) {
      const fraction = position
        ? (Number(position.origin - origin) + position.offset) / duration
        : -1;
      line.hidden = fraction < 0 || fraction >= 1;
      value.hidden = true;
      if (line.hidden) return;
      line.style.left = `${100 * fraction}%`;
      if (position?.source === holder) return;
      const top = Math.max(0, viewport.scrollTop - start);
      value.style.top = `${top}px`;
      for (const band of bands ?? []) {
        if (band.end <= top) continue;
        if (band.top >= top + viewportHeight) break;
        const row = rowAt(band, fraction * width);
        if (row === undefined) continue;
        value.textContent = label(row);
        value.hidden = false;
        break;
      }
    }
    panels.add(update);
    update(current);
    viewport.addEventListener(
      "scroll",
      () => {
        if (current) update(current);
      },
      { signal },
    );
    function leave() {
      if (current?.source === holder) move();
    }
    holder.addEventListener(
      "pointermove",
      (event) => {
        const box = holder.getBoundingClientRect();
        if (box.width)
          move({
            source: holder,
            origin,
            offset: ((event.clientX - box.left) / box.width) * duration,
          });
      },
      { signal },
    );
    holder.addEventListener("pointerleave", leave, { signal });
    holder.addEventListener("pointercancel", leave, { signal });
    signal.addEventListener("abort", () => {
      leave();
      panels.delete(update);
    });
  };
}

export function Visualization(props: {
  sandbox: Sandbox;
  cursor?: ReturnType<typeof createTimeCursor>;
  selection?: TimeSelection;
  data: Result;
  view: View;
  viewportHeight?: number;
  hint?: string | undefined;
  select: (index: number, description: string) => void;
}) {
  const viewportHeight = () => props.viewportHeight ?? defaultPanelHeight;
  const [width, resize] = createSignal(0);
  const [offset, scroll] = createSignal(0);
  const [height, setHeight] = createSignal(0);
  const [caption, setCaption] = createSignal("");
  const [error, fail] = createSignal("");
  const [retry, setRetry] = createSignal(0);
  const [zoom, setZoom] = createSignal<string>();
  const [notice, announce] = createSignal("");
  const [controls, setControls] = createSignal<readonly Control[]>([]);
  const [controlValues, setControlValues] = createSignal<ControlValues>({});
  const renderer = createMemo(() => plugin(markOf(props.view)));
  const block = createMemo(() => {
    const projection = renderer()?.projection;
    return projection ? scrollBlock(projection, width(), viewportHeight()) : 0;
  });
  // Scroll the existing drawing natively. Replace it only when we need another block.
  const start = createMemo(() => {
    const size = block();
    if (!size) return 0;
    const first = (Math.floor(offset() / size) - 1) * size;
    return Math.max(0, Math.min(first, height() - 3 * size));
  });
  let anchor: { key: string; index: number } | undefined;
  let snapshot: Result | undefined;
  let active: number | undefined;
  function clear() {
    setZoom(undefined);
    anchor = undefined;
    active = undefined;
    announce("");
    viewport?.scrollTo(0, 0);
  }
  let viewport: HTMLDivElement | undefined;
  let mount: HTMLDivElement | undefined;
  onSettled(() => {
    const element = viewport;
    if (!element) return;
    const observer = new ResizeObserver(() => resize(element.clientWidth));
    observer.observe(element);
    return () => observer.disconnect();
  });
  createEffect(
    () =>
      [
        props.data,
        props.view,
        width(),
        start(),
        themeVersion(),
        retry(),
        zoom(),
        renderer(),
        block(),
        viewportHeight(),
        utc(),
        controlValues(),
      ] as const,
    ([data, view, w, y, , , focus, visualizer, size, pixels, isUtc, heldControls]) => {
      const target = mount;
      const container = viewport;
      if (!target || !container || !w) return;
      const controller = new AbortController();
      const { signal } = controller;
      const render = async (element: HTMLDivElement) => {
        const mark = markOf(view);
        const zoomable = visualizer?.kind === "builtin" && isFlame(visualizer.projection);
        const settings =
          focus && zoomable ? { ...(typeof view === "string" ? { mark } : view), focus } : view;
        const slice = prepare(settings, data, w, y, 3 * size || pixels);
        if (slice.plugin.kind === "builtin" && typeof slice.input.height === "number") {
          slice.input.height = Math.max(pixels, Math.min(slice.input.height, slice.height - y));
        }
        const module = await resolveVisualModule(slice.plugin);
        if (signal.aborted) return;
        const key = (i: number) =>
          data.kind === "tree" ? data.frames[i]?.key : JSON.stringify(data.rows[i]);
        const label = (i: number) => {
          if (data.kind === "rows") return describe(data, slice.indices[i] ?? -1);
          const profileRows =
            "profile" in slice.input && Array.isArray(slice.input.rows)
              ? slice.input.rows
              : undefined;
          const frame = profileRows
            ? (profileRows[i] as
                | { name: string; self: number; inclusive: number; baseline?: number }
                | undefined)
            : data.frames[slice.indices[i] ?? -1];
          if (!frame) return "";
          const selfText = formatValue(frame.self, data.unit);
          const inclText = formatValue(frame.inclusive, data.unit);
          const cost = `${frame.name}, self ${selfText}, inclusive ${inclText}`;
          if (frame.baseline === undefined) return cost;
          const delta = frame.inclusive - frame.baseline;
          return `${cost}, baseline ${formatValue(frame.baseline, data.unit)}, change ${formatSignedValue(delta, data.unit)}`;
        };
        const zones = zonesFor(slice.times, isUtc);
        const drawn = await drawRows(props.sandbox, module, slice.input, w, {
          signal,
          rowCount: slice.rowCount,
          height: pixels,
          paths: slice.paths,
          zones,
          state: { controls: heldControls, selected: null },
          onControls: (next) => {
            if (!signal.aborted) setControls(next);
          },
          scroll: { viewport: container, signal },
          get active() {
            return active !== undefined &&
              snapshot === data &&
              element.contains(document.activeElement)
              ? slice.indices.indexOf(active)
              : undefined;
          },
          onActive: (i) => {
            active = slice.indices[i];
          },
          selected: anchor
            ? key(anchor.index) === anchor.key
              ? slice.indices.indexOf(anchor.index)
              : slice.indices.findIndex((i) => key(i) === anchor?.key)
            : null,
          label,
          onSelect: (i) => {
            if (signal.aborted) return;
            if (i === null) return clear();
            const index = slice.indices[i];
            if (index === undefined) return;
            const id = key(index);
            if (id !== undefined) anchor = { key: id, index };
            if (zoomable) {
              setZoom(id);
              container.scrollTo(0, 0);
            }
            announce("");
            props.select(index, label(i));
          },
        });
        if (!drawn || signal.aborted) return;
        const { element: holder, plot } = drawn;
        props.cursor?.(holder, plot, label, signal, container, y, pixels);
        const axis = plot.timeAxis;
        if (axis) {
          const shown = { from: BigInt(axis.fromNs), to: BigInt(axis.toNs) };
          props.selection?.attach(holder, () => shown, signal);
        }
        const focused = element.contains(document.activeElement);
        element.style.top = `${y}px`;
        element.replaceChildren(holder);
        if (focused) holder.focus({ preventScroll: true });
        setCaption(drawn.caption);
        setHeight(slice.height);
        if (
          anchor &&
          data !== snapshot &&
          data.kind === "rows" &&
          (visualizer?.projection === "logs" || visualizer?.projection === "waterfall")
        ) {
          const index = data.rows.findIndex((_, i) => key(i) === anchor?.key);
          if (index < 0) {
            anchor = undefined;
            announce("Selected record left the snapshot. Earlier events may be missing.");
          } else if (index !== anchor.index) {
            const delta = index - anchor.index;
            anchor.index = index;
            container.scrollTop += delta * rowHeight;
            if (delta > 0) announce(`${delta} newer rows above`);
          }
        }
        snapshot = data;
        fail("");
      };
      const frame = requestAnimationFrame(() => {
        render(target).catch((reason: unknown) => {
          if (signal.aborted) return;
          target.replaceChildren();
          setCaption("");
          fail(reason instanceof Error ? reason.message : String(reason));
        });
      });
      return () => {
        cancelAnimationFrame(frame);
        controller.abort();
      };
    },
  );
  return (
    <>
      <VisualControls
        controls={controls()}
        onChange={(name, value) => setControlValues((prev) => ({ ...prev, [name]: value }))}
      />
      <Show when={zoom()}>
        <Button onClick={clear}>Reset zoom</Button>
      </Show>
      <Show when={notice()}>
        <small role="status">
          {notice()} <Button onClick={clear}>Return to top</Button>
        </small>
      </Show>
      <Show when={error()}>
        <p role="alert">
          {error()} <Button onClick={() => setRetry((n) => n + 1)}>Retry</Button>
        </p>
      </Show>
      <div
        class={styles.viewport}
        ref={(el) => {
          viewport = el;
        }}
        onScroll={(e) => scroll(e.currentTarget.scrollTop)}
        style={{ height: error() ? "0" : `${viewportHeight()}px` }}
      >
        <div style={{ height: `${height()}px` }}>
          <div
            class={styles.visualization}
            ref={(el) => {
              mount = el;
            }}
          />
        </div>
      </div>
      <Show when={caption() || props.hint}>
        <div class={styles.captionBar}>
          <Show when={caption()}>
            <small>{caption()}</small>
          </Show>
          <Show when={props.hint}>
            <small class={styles.hint}>{props.hint}</small>
          </Show>
        </div>
      </Show>
    </>
  );
}
