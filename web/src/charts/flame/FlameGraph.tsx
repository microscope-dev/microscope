import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { uniqueId } from "../../ui/focus";
import { devicePixelRatioNow, fit } from "../canvas";
import { formatNumber } from "../scale";
import { chartColors, themeVersion } from "../theme";
import { type FlameData, frameAt, lineage, pathOf, search } from "./data";
import {
  contentHeight,
  diffBucket,
  drawFlame,
  type FlameLayout,
  hitTest,
  type Orientation,
  rowOffset,
} from "./render";

import styles from "./flame.module.css";

export interface FlameGraphProps {
  data: FlameData;
  label: string;
  orientation?: Orientation;
  /** The zoomed frame's stack path from pathOf; pass with onFocus to keep it in the URL. */
  focus?: string | null;
  onFocus?: (path: string | null) => void;
  query?: string;
  onQuery?: (query: string) => void;
  rowHeight?: number;
  formatValue?: (value: number) => string;
}

const percent = (part: number, whole: number) =>
  whole > 0 ? `${Number(((part / whole) * 100).toPrecision(3))}%` : "0%";

/**
 * A Canvas2D flamegraph or icicle graph. Click a frame to zoom to it, type to highlight
 * matching frames, hover for totals. From the keyboard, arrows walk the tree, Enter zooms to
 * the selected frame, and Escape zooms back out to the root.
 */
export function FlameGraph(props: FlameGraphProps) {
  const describedBy = uniqueId("flame-help");
  const orientation = () => props.orientation ?? "icicle";
  const rowHeight = () => props.rowHeight ?? 18;

  const [ownFocus, setOwnFocus] = createSignal<string | null>(null);
  const focusPath = () => (props.onFocus ? (props.focus ?? null) : ownFocus());
  const focus = createMemo(() => Math.max(0, frameAt(props.data, focusPath() ?? "")));
  const zoom = (frame: number) => {
    const path = frame <= 0 ? null : pathOf(props.data, frame);
    if (props.onFocus) {
      props.onFocus(path);
    } else {
      setOwnFocus(path);
    }
  };

  const [ownQuery, setOwnQuery] = createSignal("");
  const query = () => (props.onQuery ? (props.query ?? "") : ownQuery());
  const setQuery = (next: string) => (props.onQuery ? props.onQuery(next) : setOwnQuery(next));
  const matches = createMemo(() => search(props.data, query()));

  const [size, setSize] = createSignal({ width: 0, height: 0 });
  const [scroll, setScroll] = createSignal(0);
  const [hover, setHover] = createSignal(-1);
  const [pointer, setPointer] = createSignal({ x: 0, y: 0 });
  const [selected, setSelected] = createSignal(-1);
  const [said, setSaid] = createSignal("");

  let canvas: HTMLCanvasElement | undefined;
  let scroller: HTMLDivElement | undefined;
  let layout: FlameLayout | null = null;
  let pending = 0;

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
    layout = drawFlame(ctx, {
      width: canvas.width,
      height: canvas.height,
      dpr,
      data: props.data,
      focus: focus(),
      orientation: orientation(),
      rowHeight: rowHeight(),
      scroll: scroll(),
      colors: chartColors(),
      hits: query().trim() === "" ? null : matches().hits,
      hover: hover(),
      selected: selected(),
    });
    canvas.dataset.drawn = String(Number(canvas.dataset.drawn ?? 0) + 1);
  };

  createEffect(
    () =>
      [
        props.data,
        focus(),
        size(),
        scroll(),
        matches(),
        hover(),
        selected(),
        orientation(),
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
    if (orientation() === "flame") {
      // The root sits at the bottom, so start scrolled there.
      element.scrollTop = element.scrollHeight;
    }
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(pending);
    };
  });

  const frameUnder = (event: MouseEvent) => {
    const box = canvas?.getBoundingClientRect();
    if (!box || !layout) {
      return -1;
    }
    return hitTest(props.data, layout, event.clientX - box.left, event.clientY - box.top);
  };

  const describe = (frame: number) => {
    const { data } = props;
    const name = data.names[data.name[frame] ?? 0] ?? "";
    const total = data.total[frame] ?? 0;
    const all = data.total[0] ?? 0;
    const format = props.formatValue ?? formatNumber;
    const parts = [
      name,
      `total ${format(total)} (${percent(total, all)})`,
      `self ${format(data.self[frame] ?? 0)} (${percent(data.self[frame] ?? 0, all)})`,
    ];
    if (data.base) {
      const base = data.base[frame] ?? 0;
      const baseShare = (data.base[0] ?? 0) > 0 ? base / (data.base[0] ?? 1) : 0;
      const headShare = all > 0 ? total / all : 0;
      parts.push(
        baseShare === 0
          ? "new in this profile"
          : `${headShare >= baseShare ? "+" : ""}${Number(((headShare / baseShare - 1) * 100).toPrecision(3))}% vs base`,
      );
    }
    return parts;
  };

  const select = (frame: number) => {
    if (frame < 0 || frame >= props.data.count) {
      return;
    }
    setSelected(frame);
    setSaid(describe(frame).join(", "));
    // Keep the selected row on screen.
    const element = scroller;
    if (element) {
      const top = rowOffset(props.data, orientation(), rowHeight(), props.data.depth[frame] ?? 0);
      if (top < element.scrollTop) {
        element.scrollTop = top;
      } else if (top + rowHeight() > element.scrollTop + element.clientHeight) {
        element.scrollTop = top + rowHeight() - element.clientHeight;
      }
    }
  };

  /** Children of a frame: the frames at the next depth whose parent it is. */
  const children = (frame: number) => {
    const { data } = props;
    const level = data.levels[(data.depth[frame] ?? 0) + 1];
    return level ? [...level].filter((each) => data.parent[each] === frame) : [];
  };

  const sibling = (frame: number, step: number) => {
    const { data } = props;
    const depth = data.depth[frame] ?? 0;
    const level = data.levels[depth];
    if (depth <= (data.depth[focus()] ?? 0) || !level) {
      return frame;
    }
    const next = level[level.indexOf(frame) + step];
    const lo = data.start[focus()] ?? 0;
    const hi = lo + (data.total[focus()] ?? 0);
    // Only frames inside the zoomed span are on screen.
    return next !== undefined && (data.start[next] ?? 0) >= lo && (data.start[next] ?? 0) < hi
      ? next
      : frame;
  };

  const onKey = (event: KeyboardEvent) => {
    const { data } = props;
    const current = selected() < 0 ? focus() : selected();
    const toRoot = orientation() === "icicle" ? "ArrowUp" : "ArrowDown";
    const toLeaf = orientation() === "icicle" ? "ArrowDown" : "ArrowUp";
    let handled = true;
    if (event.key === toRoot) {
      select(Math.max(0, data.parent[current] ?? 0));
    } else if (event.key === toLeaf) {
      const kids = children(current);
      const widest = kids.reduce(
        (best, each) => ((data.total[each] ?? 0) > (data.total[best] ?? -1) ? each : best),
        -1,
      );
      select(widest === -1 ? current : widest);
    } else if (event.key === "ArrowLeft") {
      select(sibling(current, -1));
    } else if (event.key === "ArrowRight") {
      select(sibling(current, 1));
    } else if (event.key === "Enter") {
      zoom(current);
    } else if (event.key === "Escape" && focus() !== 0) {
      zoom(0);
    } else {
      handled = false;
    }
    if (handled) {
      event.preventDefault();
    }
  };

  const tooltip = createMemo(() => (hover() < 0 ? null : describe(hover())));
  const crumbs = createMemo(() => lineage(props.data, focus()));
  const nameOf = (frame: number) => props.data.names[props.data.name[frame] ?? 0] ?? "";

  return (
    <div class={styles.flame}>
      <div class={styles.toolbar}>
        <nav aria-label="Zoom path" class={styles.crumbs}>
          <For each={crumbs()}>
            {(frame, index) => (
              <>
                <Show when={index() > 0}>
                  <span aria-hidden="true" class={styles.sep}>
                    ›
                  </span>
                </Show>
                <button
                  type="button"
                  class={styles.crumb}
                  aria-current={frame === focus() ? "location" : undefined}
                  onClick={() => zoom(frame)}
                >
                  {nameOf(frame)}
                </button>
              </>
            )}
          </For>
        </nav>
        <input
          type="search"
          class={styles.search}
          aria-label="Search frames"
          placeholder="Search frames"
          value={query()}
          onInput={(event) => setQuery(event.currentTarget.value)}
        />
        <output class={styles.matches} aria-live="polite">
          <Show when={query().trim() !== ""}>
            {`${percent(matches().samples, props.data.total[0] ?? 0)} of samples match`}
          </Show>
        </output>
      </div>
      <div
        ref={(element) => {
          scroller = element;
        }}
        class={styles.scroller}
        onScroll={(event) => setScroll(event.currentTarget.scrollTop)}
      >
        <div style={{ height: `${contentHeight(props.data, rowHeight())}px` }}>
          <canvas
            ref={(element) => {
              canvas = element;
            }}
            // No ARIA widget fits a flamegraph; application is the role for custom keyboard controls.
            // oxlint-disable-next-line jsx-a11y/no-interactive-element-to-noninteractive-role
            role="application"
            aria-roledescription="flamegraph"
            aria-label={props.label}
            aria-describedby={describedBy}
            tabindex="0"
            class={styles.canvas}
            style={{ height: `${size().height}px` }}
            data-focus={focus()}
            data-selected={selected()}
            onPointerMove={(event) => {
              setHover(frameUnder(event));
              setPointer({ x: event.offsetX, y: event.offsetY });
            }}
            onPointerLeave={() => setHover(-1)}
            onClick={(event) => {
              const frame = frameUnder(event);
              if (frame >= 0) {
                setSelected(frame);
                zoom(frame);
              }
            }}
            onKeyDown={onKey}
            onFocus={() => {
              if (selected() < 0) {
                select(focus());
              }
            }}
          />
        </div>
      </div>
      <p id={describedBy} class="visually-hidden">
        Arrow keys move between frames, Enter zooms to the selected frame, and Escape zooms out.
      </p>
      <p class="visually-hidden" aria-live="polite">
        {said()}
      </p>
      <Show when={tooltip()}>
        {(lines) => (
          <div
            class={styles.tooltip}
            aria-hidden="true"
            data-diff={props.data.base ? diffBucket(props.data, hover()) : undefined}
            style={{
              left: pointer().x > size().width / 2 ? undefined : `${pointer().x + 12}px`,
              right:
                pointer().x > size().width / 2 ? `${size().width - pointer().x + 12}px` : undefined,
              top: `${Math.min(pointer().y + 48, size().height)}px`,
            }}
          >
            <div class={styles.tipName}>{lines()[0]}</div>
            <For each={lines().slice(1)}>{(line) => <div>{line}</div>}</For>
          </div>
        )}
      </Show>
    </div>
  );
}
