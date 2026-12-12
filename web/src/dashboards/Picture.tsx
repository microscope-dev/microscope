import { createEffect, createSignal, onSettled, Show } from "solid-js";

import { themeVersion } from "../charts/theme";
import { Button } from "../ui/Button";
import { drawRows } from "../visualize/draw";
import type { Sandbox } from "../visualize/sandbox";
import { markOf, type Result, type View } from "./model";
import { prepare } from "./packages";
import { rowHeight } from "./packages/project";

import styles from "./board.module.css";

export function describe(data: Result, index: number) {
  if (data.kind === "tree") {
    const frame = data.frames[index];
    return frame
      ? `${frame.name} · self ${frame.self} · inclusive ${frame.inclusive} ${data.unit}`
      : "";
  }
  return (
    data.rows[index]
      ?.map((value, i) => `${data.columns[i]?.name}: ${value ?? "missing"}`)
      .join(" · ") ?? ""
  );
}

export function Picture(props: {
  sandbox: Sandbox;
  data: Result;
  view: View;
  select: (index: number) => void;
}) {
  const [width, resize] = createSignal(0);
  const [offset, scroll] = createSignal(0);
  const [height, setHeight] = createSignal(0);
  const [caption, setCaption] = createSignal("");
  const [error, fail] = createSignal("");
  const [retry, setRetry] = createSignal(0);
  const [zoom, setZoom] = createSignal<string>();
  const [notice, announce] = createSignal("");
  let anchor: { key: string; index: number } | undefined;
  function clear() {
    setZoom(undefined);
    anchor = undefined;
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
    () => [props.data, props.view, width(), offset(), themeVersion(), retry(), zoom()] as const,
    ([data, view, w, y, , , focus]) => {
      const target = mount;
      if (!target || !w) return;
      const controller = new AbortController();
      const { signal } = controller;
      async function render(element: HTMLDivElement) {
        const mark = markOf(view);
        const flame = mark === "flame" || mark === "differential";
        const settings =
          focus && flame ? { ...(typeof view === "string" ? { mark } : view), focus } : view;
        const slice = prepare(settings, data, w, y, 216);
        const key = (i: number) =>
          data.kind === "tree" ? data.frames[i]?.key : JSON.stringify(data.rows[i]);
        const answer = await drawRows(props.sandbox, slice.code, slice.input, w, {
          signal,
          selected: anchor ? slice.indices.findIndex((i) => key(i) === anchor?.key) : null,
          label: (i) => describe(data, slice.indices[i] ?? -1),
          onSelect: (i) => {
            if (i === null) return clear();
            const index = slice.indices[i];
            if (index === undefined) return;
            const id = key(index);
            if (id !== undefined) anchor = { key: id, index };
            if (flame) {
              setZoom(id);
              viewport?.scrollTo(0, 0);
            }
            announce("");
            props.select(index);
          },
        });
        if (!answer || signal.aborted) return;
        const focused = element.contains(document.activeElement);
        element.replaceChildren(answer.element);
        if (focused) answer.element.focus({ preventScroll: true });
        setHeight(slice.height);
        if (anchor && data.kind === "rows" && (mark === "logs" || mark === "waterfall")) {
          const index = data.rows.findIndex((_, i) => key(i) === anchor?.key);
          if (index < 0) {
            anchor = undefined;
            announce("Selected record left the snapshot. Earlier events may be missing.");
          } else if (index !== anchor.index) {
            const delta = index - anchor.index;
            anchor.index = index;
            if (viewport) viewport.scrollTop += delta * rowHeight;
            if (delta > 0) announce(`${delta} newer rows above`);
          }
        }
        setCaption(answer.caption);
        fail("");
      }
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
        style={{ height: error() ? "0" : "216px" }}
      >
        <div style={{ height: `${height()}px` }}>
          <div
            class={styles.picture}
            ref={(el) => {
              mount = el;
            }}
          />
        </div>
      </div>
      <Show when={caption()}>
        <small>{caption()}</small>
      </Show>
    </>
  );
}
