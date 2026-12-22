import type { JSX } from "@solidjs/web";
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  onSettled,
  Show,
  untrack,
} from "solid-js";

import { createTimeSelection } from "../../time/drag";
import { aria, uniqueId } from "../../ui/focus";
import { useFormFactor } from "../../ui/viewport";
import { duration } from "../requests/span";
import { type Column, createColumn, Divider } from "./Divider";
import type { Match, Row } from "./filter";
import type { Line, Segment, Span, Trace } from "./model";
import { ticks, type Window } from "./ruler";

import styles from "./trace.module.css";

/** Something to mark on a bar: a log or an event. */
export interface Mark {
  at: number;
  error: boolean;
}

/** Rows drawn beyond each edge, so scrolling does not show gaps. */
const SPARE = 8;
/** Deeper rows stay at this indent, or their names would have no room. */
const DEEPEST = 14;
/** The least room for each time on the ruler, in pixels. */
const TICK = 60;
/** The shortest window to zoom into, in nanoseconds. */
const SHORTEST = 100;

const NAMES: Column = {
  key: "microscope-trace-names",
  side: "left",
  usual: (total) => Math.max(220, Math.min(460, total * 0.42)),
  least: 180,
  beside: 240,
};

export interface WaterfallProps {
  trace: Trace;
  rows: readonly Row[];
  found: Match | null;
  folded: ReadonlySet<Line>;
  selected: Line;
  /** A row to scroll to, each time this changes. */
  target: { line: Line; center: boolean };
  marks: (line: Line) => readonly Mark[];
  color: (service: string) => string;
  select: (line: Line) => void;
  open: (span: Span) => void;
  toggle: (line: Line) => void;
}

/** Joins the bars of a run that would touch on screen, so a long one stays cheap to draw. */
function bars(line: Line, view: Window) {
  if (line.kind === "span") return [line];
  const near = (view.to - view.from) / 500;
  const joined: { start: number; end: number; error: boolean; critical: boolean }[] = [];
  for (const { start, end, error, critical } of line.children) {
    const last = joined.at(-1);
    if (last && last.error === error && last.critical === critical && start - last.end < near) {
      last.end = Math.max(last.end, end);
    } else joined.push({ start, end, error, critical });
  }
  return joined;
}

export function Waterfall(props: WaterfallProps) {
  const id = uniqueId("waterfall");
  const factor = useFormFactor();
  const rowHeight = () => (factor() === "phone" ? 34 : 28);
  const [top, setTop] = createSignal(0);
  const [height, setHeight] = createSignal(0);
  const [timeWidth, setTimeWidth] = createSignal(0);
  const [zoom, setZoom] = createSignal<Window | null>(null);
  let waterfall: HTMLElement | undefined;
  const names = createColumn(NAMES, () => waterfall);
  let scroller: HTMLDivElement | undefined;
  let times: HTMLDivElement | undefined;

  const view = createMemo<Window>(() => zoom() ?? { from: 0, to: props.trace.end || 1 });
  const percent = (at: number) => (100 * (at - view().from)) / (view().to - view().from);
  const visible = ({ start, end }: { start: number; end: number }) =>
    end >= view().from && start <= view().to;
  const marked = createMemo(() =>
    ticks(view(), Math.max(2, Math.min(6, Math.floor(timeWidth() / TICK)))),
  );

  const first = createMemo(() => Math.max(0, Math.floor(top() / rowHeight()) - SPARE));
  const shown = createMemo(() =>
    props.rows.slice(first(), first() + Math.ceil(height() / rowHeight()) + 2 * SPARE),
  );
  const rowId = (row: Row) => `${id}-${row.line.id}`;
  const active = () => {
    const row = shown().find(({ line }) => line === props.selected);
    return row && rowId(row);
  };

  onSettled(() => {
    if (!scroller || !times) return;
    const observer = new ResizeObserver(() => {
      setHeight(scroller?.clientHeight ?? 0);
      setTimeWidth(times?.clientWidth ?? 0);
    });
    observer.observe(scroller);
    observer.observe(times);
    return () => observer.disconnect();
  });
  createEffect(
    () => {
      const { target } = props;
      const index = untrack(() => props.rows.findIndex((row) => row.line === target.line));
      return { target, index, size: rowHeight() };
    },
    ({ target, index, size }) => {
      if (!scroller || index < 0) return;
      const at = index * size;
      const room = scroller.clientHeight - size;
      if (target.center) scroller.scrollTop = at - room / 2;
      else if (at < scroller.scrollTop) scroller.scrollTop = at;
      else if (at > scroller.scrollTop + room) scroller.scrollTop = at - room;
    },
  );

  const selection = createTimeSelection({
    select: ({ from, to }) =>
      setZoom({ from: Number(from), to: Math.max(Number(to), Number(from) + SHORTEST) }),
    widen: () => setZoom(null),
  });
  const across = () => ({
    from: BigInt(Math.floor(view().from)),
    to: BigInt(Math.ceil(view().to)),
  });
  /** Anything drawn against time. Dragging across it zooms. */
  function Timeline(timeline: { class?: string | undefined; children: JSX.Element }) {
    const events = new AbortController();
    onCleanup(() => events.abort());
    return (
      <div
        class={[styles.time, timeline.class]}
        ref={(element) => selection.attach(element, across, events.signal)}
      >
        {timeline.children}
      </div>
    );
  }

  function press(event: KeyboardEvent) {
    const at = props.rows.findIndex((row) => row.line === props.selected);
    const line = props.rows[at]?.line;
    if (!line || event.metaKey || event.ctrlKey || event.altKey) return;
    const go = (index: number) => {
      const row = props.rows[Math.max(0, Math.min(props.rows.length - 1, index))];
      if (row) props.select(row.line);
    };
    const open = line.children.length > 0 && !props.folded.has(line);
    const page = Math.max(1, Math.floor(height() / rowHeight()) - 1);
    const actions: Record<string, () => void> = {
      ArrowDown: () => go(at + 1),
      ArrowUp: () => go(at - 1),
      PageDown: () => go(at + page),
      PageUp: () => go(at - page),
      Home: () => go(0),
      End: () => go(props.rows.length - 1),
      ArrowRight: () => {
        if (open) go(at + 1);
        else if (line.children.length > 0) props.toggle(line);
      },
      ArrowLeft: () => {
        if (open) props.toggle(line);
        else if (line.parent) props.select(line.parent);
      },
    };
    const action = actions[event.key];
    if (action) {
      event.preventDefault();
      action();
    }
  }
  function click(event: MouseEvent) {
    const at = event.target instanceof Element ? event.target : null;
    const index = Number(at?.closest<HTMLElement>("[data-row]")?.dataset.row ?? -1);
    const line = props.rows[index]?.line;
    if (!line) return;
    if (at?.closest("[data-fold]")) props.toggle(line);
    else props.select(line);
  }

  const paint = (error: boolean, service: string) =>
    error ? "var(--status-err)" : props.color(service);
  const segments = createMemo(() => {
    const width = view().to - view().from;
    return props.trace.path.filter(
      ({ from, to }) => to > view().from && from < view().to && (to - from) / width > 0.001,
    );
  });

  function Step(step: { segment: Segment }) {
    const { from, to, span } = step.segment;
    const width = () => percent(to) - percent(from);
    const chosen = () =>
      props.selected.kind === "span" && props.trace.lineOf.get(span) === props.selected;
    return (
      <button
        type="button"
        tabindex="-1"
        class={[
          chosen() && styles.chosen,
          props.found !== null && !props.found.spans.has(span) && styles.faded,
        ]}
        title={`${span.name}, ${span.service}, ${duration(to - from)}`}
        style={{
          left: `${percent(from)}%`,
          width: `${width()}%`,
          background: paint(span.error, span.service),
        }}
        onClick={() => props.open(span)}
      >
        {width() < 5 ? "" : span.name}
      </button>
    );
  }

  function Entry(entry: { row: Row }) {
    const { row } = entry;
    const { line, depth, index } = row;
    const parent = line.parent?.kind === "run" ? line.parent.parent : line.parent;
    const right = () => Math.max(0, Math.min(100, percent(line.end)));
    const left = () => Math.max(0, Math.min(100, percent(line.start)));
    return (
      <div
        role="treeitem"
        id={rowId(row)}
        data-row={index}
        aria-level={depth + 1}
        aria-selected={aria(line === props.selected)}
        aria-expanded={line.children.length > 0 ? aria(!props.folded.has(line)) : undefined}
        class={[
          styles.row,
          styles.columns,
          props.found !== null && !props.found.lines.has(line) && styles.dim,
        ]}
        style={{ top: `${index * rowHeight()}px`, height: `${rowHeight()}px` }}
      >
        <div class={styles.name}>
          <For each={Array.from({ length: Math.min(depth, DEEPEST) })}>
            {() => <i class={styles.guide} />}
          </For>
          <span
            class={styles.fold}
            data-fold={line.children.length > 0 ? "" : undefined}
            aria-hidden="true"
          >
            {line.children.length === 0 ? "" : props.folded.has(line) ? "▸" : "▾"}
          </span>
          <i class={styles.square} style={{ background: props.color(line.service) }} />
          <span class={[styles.cut, line.error && styles.bad]} title={line.name}>
            {line.error ? "! " : ""}
            {line.name}
          </span>{" "}
          <Show when={line.kind === "run"}>
            <b>×{line.children.length}</b>{" "}
          </Show>
          <Show when={parent?.service !== line.service}>
            <small>{line.service}</small>{" "}
          </Show>
        </div>
        <Timeline>
          <div class={styles.clip}>
            <For each={bars(line, view())}>
              {(bar) => (
                <i
                  class={[styles.bar, bar.critical && styles.critical]}
                  style={{
                    left: `${percent(bar.start)}%`,
                    width: `${percent(bar.end) - percent(bar.start)}%`,
                    background: paint(bar.error, line.service),
                  }}
                />
              )}
            </For>
            <For each={props.marks(line)}>
              {(mark) => (
                <i
                  class={[styles.mark, mark.error && styles.fault]}
                  style={{ left: `${percent(mark.at)}%` }}
                />
              )}
            </For>
          </div>
          <Show when={visible(line)}>
            <span
              class={styles.length}
              style={
                right() <= 86 || left() < 14
                  ? { left: `${right()}%` }
                  : { right: `${100 - left()}%` }
              }
            >
              {duration(line.duration)}
            </span>
          </Show>
        </Timeline>
      </div>
    );
  }

  return (
    <section
      ref={(element) => {
        waterfall = element;
      }}
      class={styles.waterfall}
      style={{ "--name": factor() === "phone" ? undefined : `${names.width()}px` }}
      aria-label="Waterfall"
    >
      <div class={styles.top}>
        <div class={styles.columns}>
          <div class={styles.name}>
            <Show when={zoom()}>
              <button type="button" class={styles.link} onClick={() => setZoom(null)}>
                Reset zoom
              </button>
            </Show>
          </div>
          <Timeline class={styles.ruler}>
            <For each={marked()} keyed={({ at }) => at}>
              {(tick) => <span style={{ left: `${percent(tick().at)}%` }}>{tick().label}</span>}
            </For>
          </Timeline>
        </div>
        <div class={styles.columns}>
          <div class={styles.name}>Critical path</div>
          <Timeline class={styles.path}>
            <div class={styles.clip}>
              <For each={segments()}>{(segment) => <Step segment={segment} />}</For>
            </div>
          </Timeline>
        </div>
      </div>
      <div
        ref={(element) => {
          scroller = element;
        }}
        class={styles.scroller}
        data-chart-scroll=""
        role="tree"
        aria-label="Spans"
        tabindex="0"
        aria-activedescendant={active()}
        onScroll={(event) => setTop(event.currentTarget.scrollTop)}
        onKeyDown={press}
        onClick={click}
      >
        <div
          role="presentation"
          class={styles.sheet}
          style={{ height: `${props.rows.length * rowHeight()}px` }}
        >
          <div class={[styles.columns, styles.lines]} aria-hidden="true">
            <span />
            <div
              ref={(element) => {
                times = element;
              }}
              class={styles.time}
            >
              <div class={styles.clip}>
                <For each={marked()} keyed={({ at }) => at}>
                  {(tick) => <i style={{ left: `${percent(tick().at)}%` }} />}
                </For>
                <Show when={!props.trace.incomplete}>
                  <i
                    class={styles.response}
                    title="Response sent"
                    style={{ left: `${percent(props.trace.root.end)}%` }}
                  />
                </Show>
              </div>
            </div>
          </div>
          <For each={shown()}>{(row) => <Entry row={row} />}</For>
        </div>
      </div>
      <Show when={factor() !== "phone"}>
        <Divider label="Resize names" class={styles.afterNames} column={names} />
      </Show>
      <Show when={props.rows.length === 0}>
        <div class={styles.none}>No matching spans</div>
      </Show>
    </section>
  );
}
