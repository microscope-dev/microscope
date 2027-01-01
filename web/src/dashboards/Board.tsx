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

import type { Capture, Input } from "../profiler/source";
import { usePageCommands } from "../shell/pageCommands";
import { createTimeSelection, type TimeSelection, type WindowNs } from "../time/drag";
import { utc } from "../time/zone";
import { Button } from "../ui/Button";
import { Sandbox } from "../visualize/sandbox";
import { Session } from "./editor";
import {
  type Focus,
  narrow,
  pick,
  profileScope,
  sqlFocus,
  urlWithTrace,
  waterfallTraces,
} from "./focus";
import { createLayout, rows as gridRows, type Size } from "./layout";
import {
  autoPanelHeight,
  type Dashboard,
  type Frame,
  markOf,
  type Panel,
  type Result,
  type Rows,
} from "./model";
import { createProfiles, ProfileDetails } from "./profiles";
import { type Answer, queryOf, refreshes } from "./refresh";
import { requestSnapshot } from "./requests/overview";
import { Requests } from "./requests/Requests";
import { type Scope, sqlReader } from "./sql";
import { createTimeCursor, Visualization } from "./Visualization";

import styles from "./board.module.css";

export function download(board: Dashboard) {
  const anchor = document.createElement("a");
  anchor.href = URL.createObjectURL(
    new Blob([JSON.stringify(board, null, 2) + "\n"], { type: "application/json" }),
  );
  anchor.download = `${board.title}.json`;
  anchor.click();
  setTimeout(() => URL.revokeObjectURL(anchor.href), 0);
}

export interface Source {
  name: string;
  scope: Scope;
  kind: "run" | "capture" | "cloud";
  active?: boolean;
  inputs: Input[];
  server?: Capture;
  captureId?: number;
}

type OpenTrace = (trace: string, span: string, data: Rows) => void;

function Card(props: {
  openTrace: OpenTrace | undefined;
  panel: Panel;
  singleRowProfile: boolean;
  availableHeight: number;
  layout: ReturnType<typeof createLayout>;
  edit: (() => void) | undefined;
  answer: Answer | undefined;
  focus: Focus;
  sandbox: Sandbox;
  cursor: ReturnType<typeof createTimeCursor>;
  selection: TimeSelection;
  zoom: (window: WindowNs) => void;
  retry: () => void;
  choose: (data: Result, index: number, description: string) => void;
  showAllFrames: boolean;
  onShowAllFrames: (all: boolean) => void;
}) {
  const [raw, toggle] = createSignal(false);
  const [preview, setPreview] = createSignal<Size>();
  const height = () =>
    preview()?.height ??
    autoPanelHeight(props.panel, props.singleRowProfile, props.availableHeight);
  const snapshot = createMemo(() => {
    const result = props.answer?.data;
    return result?.kind === "rows" ? narrow(result, props.focus) : result;
  });
  const [selectedTrace, selectTrace] = createSignal("");
  const groups = createMemo(() => {
    const result = snapshot();
    const view = props.panel.view;
    if (raw() || markOf(view) !== "waterfall" || result?.kind !== "rows") return;
    return waterfallTraces(result, typeof view === "string" ? {} : view.fields);
  });
  const trace = () => {
    const options = groups();
    if (!options) return;
    if (options.has(selectedTrace())) return selectedTrace();
    if (props.focus.trace && options.has(props.focus.trace)) return props.focus.trace;
    return options.keys().next().value;
  };
  const data = createMemo(() => {
    const result = snapshot();
    const rows = groups()?.get(trace() ?? "");
    return rows && result?.kind === "rows" ? { ...result, rows } : result;
  });
  const isExplorer = () => {
    const view = props.panel.view;
    return (
      props.openTrace &&
      typeof view !== "string" &&
      view.mark === "traces" &&
      view.explorer === true
    );
  };
  const explorer = createMemo(() => {
    const result = data();
    if (!isExplorer() || raw() || result?.kind !== "rows") return;
    return requestSnapshot(result);
  });
  const count = () => {
    const result = data();
    return result?.kind === "rows" ? result.rows.length : result?.frames.length;
  };
  return (
    <section
      class={styles.card}
      data-explorer={explorer() && !props.edit ? "" : undefined}
      data-panel={props.panel.id}
      style={{
        "grid-column": `span ${preview()?.width ?? props.panel.width}`,
        "--panel-rows": gridRows(height()),
      }}
      aria-label={props.panel.title}
      aria-busy={props.answer?.loading ? "true" : "false"}
      data-stale={props.answer?.stale ? "" : undefined}
    >
      <div class={styles.content}>
        <Show when={!explorer() || props.edit || !count()}>
          <header>
            <h2>
              <Show when={props.edit} fallback={props.panel.title}>
                <button
                  type="button"
                  data-handle="move"
                  aria-label={`Move panel: ${props.panel.title}`}
                  title="Drag or use arrow keys to move"
                  onPointerDown={(e) => props.layout.start(e, props.panel, "move", setPreview)}
                  onKeyDown={(e) => props.layout.key(e, props.panel, "move")}
                >
                  {props.panel.title}
                </button>
              </Show>
            </h2>
            <Show when={data()}>
              <small>
                {count()} {props.panel.profile ? "frames" : "rows"}
                {data()?.truncated ? ", truncated" : ""}
              </small>
              <Show when={props.panel.profile}>
                <Button
                  variant={props.showAllFrames ? "primary" : "ghost"}
                  aria-pressed={props.showAllFrames ? "true" : "false"}
                  onClick={() => props.onShowAllFrames(!props.showAllFrames)}
                >
                  Show all frames
                </Button>
              </Show>
              <Button variant="ghost" onClick={() => toggle((v) => !v)}>
                {raw() ? "Chart" : "Data"}
              </Button>
            </Show>
            <Show when={props.edit} keyed>
              {(edit) => (
                <Button
                  variant="ghost"
                  aria-label={`Edit panel: ${props.panel.title}`}
                  title="Edit panel"
                  onClick={edit}
                >
                  •••
                </Button>
              )}
            </Show>
          </header>
        </Show>
        <Show when={groups()}>
          {(options) => (
            <label>
              Trace{" "}
              <select
                aria-label="Waterfall trace"
                value={trace()}
                onChange={(e) => {
                  const next = e.currentTarget.value;
                  selectTrace(next);
                  if (!props.openTrace) {
                    history.replaceState(
                      history.state,
                      "",
                      urlWithTrace(
                        window.location.pathname,
                        window.location.search,
                        window.location.hash,
                        next,
                      ),
                    );
                  }
                }}
              >
                <For each={Array.from(options().keys())}>
                  {(id) => (
                    <option value={id}>
                      {id || "Missing ID"} ({options().get(id)?.length} spans)
                    </option>
                  )}
                </For>
              </select>
            </label>
          )}
        </Show>
        <Show when={props.answer?.loading && !data()}>
          <small role="status">Reading…</small>
        </Show>
        <Show when={props.answer?.error}>
          <p role="alert">
            {data() ? "Stale: " : ""}
            {props.answer?.error} <Button onClick={() => props.retry()}>Retry</Button>
          </p>
        </Show>
        <Show when={data()}>
          {(result) => (
            <Show
              when={count()}
              fallback={<p>{props.answer?.stale ? "Reading…" : "No data in this selection."}</p>}
            >
              <Show
                when={explorer()}
                fallback={
                  <Visualization
                    viewportHeight={height()}
                    sandbox={props.sandbox}
                    cursor={props.cursor}
                    selection={props.selection}
                    data={result()}
                    view={raw() ? (props.panel.profile ? "tree" : "table") : props.panel.view}
                    hint={props.panel.profile && !raw() ? "Click a frame for details" : undefined}
                    select={(i, description) => props.choose(result(), i, description)}
                  />
                }
              >
                {(rows) => (
                  <Requests
                    data={rows()}
                    selection={props.selection}
                    zoom={props.zoom}
                    open={(id, span) => props.openTrace?.(id, span, rows())}
                  />
                )}
              </Show>
            </Show>
          )}
        </Show>
        <Show when={!isExplorer() || props.edit}>
          <details>
            <summary>
              {markOf(props.panel.view)}, {props.panel.profile ? "CPU by time overlap" : "SQL"}
            </summary>
            <code>{props.panel.sql ?? "Sampled CPU, not attributed to a request"}</code>
          </details>
        </Show>
      </div>
      <Show when={props.edit}>
        <button
          type="button"
          data-handle="resize"
          aria-label={`Resize panel: ${props.panel.title}`}
          title="Drag or use arrow keys to resize"
          onPointerDown={(e) => props.layout.start(e, props.panel, "resize", setPreview)}
          onKeyDown={(e) => props.layout.key(e, props.panel, "resize")}
        />
      </Show>
    </section>
  );
}

export function Board(props: {
  openTrace?: OpenTrace;
  /** Only the time in its scope can change while the board is mounted. */
  source: Source;
  dashboard: Dashboard;
  change: (board: Dashboard) => void;
  /** Milliseconds between reads of live data, or null when it is not followed. */
  every: number | null;
  zoom: (window: WindowNs) => void;
  zoomOut: () => void;
  initialFocus?: Focus;
  clearFocus?: () => void;
  editing?: boolean;
}) {
  const source = untrack(() => props.source);
  const scope = () => props.source.scope;
  const layout = createLayout(() => props.dashboard, props.change);
  const [editing, edit] = createSignal<Panel>();
  const sandbox = new Sandbox("/visualizer-frame");
  const cursor = createTimeCursor();
  // Redrawing a chart would end a drag over it, so answers wait for the drag.
  let held: Map<string, Answer> | undefined;
  const selection = createTimeSelection({
    select: (window) => props.zoom(window),
    widen: () => props.zoomOut(),
    settle: () => {
      if (held) publish(held);
      held = undefined;
    },
  });
  const profiles = createProfiles();
  const sql = sqlReader();
  const [answers, publish] = createSignal(new Map<string, Answer>());
  const emptyFocus: Focus = {};
  const initial = () => props.initialFocus ?? emptyFocus;
  // Identifies the time shown. It leaves out when a live range was paused, which moves nothing.
  const time = createMemo(() => {
    const { fromNs, toNs, seconds, today } = scope();
    return JSON.stringify([fromNs, toNs, seconds, today && utc()]);
  });
  // A selection belongs to the time it was made in, and going back to that time restores it.
  const [narrowed, setNarrowed] = createSignal<{ focus: Focus; time: string } | null>(null);
  const focus = createMemo(() => {
    const current = narrowed();
    return current?.time === time() ? current.focus : initial();
  });
  const [picked, inspect] = createSignal("");
  const [frame, showFrame] = createSignal<Frame>();
  const [showAllFrames, setShowAllFrames] = createSignal(false);
  const [availableHeight, setAvailableHeight] = createSignal(480);
  let gridElement: HTMLDivElement | undefined;
  const singleRowProfile = createMemo(
    () =>
      props.dashboard.panels.length > 0 &&
      props.dashboard.panels.every((panel) => Boolean(panel.profile)) &&
      props.dashboard.panels.reduce((sum, panel) => sum + panel.width, 0) <= 12,
  );
  let opening: Promise<void> | undefined;
  const reads = refreshes(
    async (query, signal) => {
      const [bound, selected] = untrack(() => [scope(), focus()] as const);
      if (query.profile) {
        if (source.server) {
          opening ??= Promise.resolve(profiles.openServer(source.server));
          await opening;
        } else if (source.kind !== "cloud" && source.inputs.length === 0)
          throw new Error("No CPU capture for this run");
        if (source.inputs.length > 0) {
          opening ??= profiles.open(source.inputs);
          await opening;
        }
        return profiles.read(
          { ...profileScope(bound, selected), showAllFrames: untrack(showAllFrames) },
          signal,
        );
      }
      if (source.kind === "capture")
        throw new Error("SQL requires a telemetry run or a hosted project");
      const narrowest = { ...bound, ...sqlFocus(query.sql, selected, bound) };
      return sql.read(source.kind === "run", narrowest, query.sql, signal);
    },
    (next) => {
      if (![...next.values()].some((answer) => answer.data)) {
        inspect("");
        showFrame();
      }
      if (selection.dragging()) held = next;
      else publish(next);
    },
  );
  const readable = () =>
    source.active
      ? props.dashboard.panels.filter((panel) => !panel.profile)
      : props.dashboard.panels;
  let readAt = Date.now();
  const refresh = () => {
    readAt = Date.now();
    reads.update(readable(), true);
  };
  usePageCommands(() => [
    {
      id: "dashboard.refresh",
      title: "Refresh dashboard",
      group: "Dashboard",
      keywords: "reload panels queries rerun",
      run: refresh,
    },
    {
      id: "dashboard.export",
      title: "Export dashboard JSON",
      group: "Dashboard",
      keywords: "download save file layout",
      run: () => download(props.dashboard),
    },
  ]);
  let previous: Focus = {};
  let shown: string | undefined;
  let previousAllFrames = false;
  createEffect(
    () => [readable(), focus(), time(), scope(), showAllFrames()] as const,
    ([panels, next, window, bound, allFrames]) => {
      const moved = shown !== undefined && shown !== window;
      shown = window;
      if (moved) {
        previous = next;
        previousAllFrames = allFrames;
        readAt = Date.now();
        inspect("");
        showFrame();
        reads.update(panels, "window");
        return;
      }
      const framesToggled = previousAllFrames !== allFrames;
      previousAllFrames = allFrames;
      const bucketChanged =
        previous.bucket?.fromNs !== next.bucket?.fromNs ||
        previous.bucket?.toNs !== next.bucket?.toNs;
      reads.update(panels, (query) =>
        query.profile
          ? framesToggled || bucketChanged || previous.span !== next.span || previous.fn !== next.fn
          : JSON.stringify(sqlFocus(query.sql, previous, bound)) !==
            JSON.stringify(sqlFocus(query.sql, next, bound)),
      );
      previous = next;
    },
  );
  function reset(next: { focus: Focus; time: string } | null) {
    setNarrowed(next);
    inspect("");
    showFrame();
  }
  const binding = crypto.getRandomValues(new Uint32Array(4)).join("-");
  const back = (event: PopStateEvent) => {
    reset(event.state?.binding === binding ? event.state.dashboardFocus : null);
  };
  const follow = () => {
    const loading = [...untrack(answers).values()].some((answer) => answer.loading);
    if (!document.hidden && !loading && !selection.dragging()) refresh();
  };
  createEffect(
    () => props.every,
    (every) => {
      if (every === null) return;
      const resume = () => {
        if (Date.now() - readAt >= every) follow();
      };
      resume();
      const timer = setInterval(follow, every);
      document.addEventListener("visibilitychange", resume);
      return () => {
        clearInterval(timer);
        document.removeEventListener("visibilitychange", resume);
      };
    },
  );
  const measure = () => {
    const top = gridElement?.getBoundingClientRect().top ?? 0;
    const room = Math.floor((window.innerHeight - top - 168) / 24) * 24;
    setAvailableHeight(Math.max(480, Math.min(960, room)));
  };
  onSettled(() => {
    if (props.openTrace && typeof history.state?.dashboardScroll === "number")
      document.querySelector("main")?.scrollTo(0, history.state.dashboardScroll);
    measure();
    window.addEventListener("resize", measure);
    window.addEventListener("popstate", back);
    return () => {
      window.removeEventListener("resize", measure);
      window.removeEventListener("popstate", back);
    };
  });
  onCleanup(() => {
    reads.clear();
    profiles.dispose();
    sql.dispose();
    sandbox.dispose();
  });
  function choose(panel: Panel, data: Result, index: number, description: string) {
    const current = focus();
    const next = data.kind === "rows" ? pick(current, data, index, panel.sql ?? "") : current;
    if (
      props.openTrace &&
      !props.editing &&
      data.kind === "rows" &&
      next.trace &&
      next !== current &&
      !next.span
    ) {
      props.openTrace(next.trace, "", data);
      return;
    }
    if (next !== current) {
      const focused = { focus: next, time: time() };
      const url = props.openTrace
        ? ""
        : urlWithTrace(
            window.location.pathname,
            window.location.search,
            window.location.hash,
            next.trace,
          );
      history.pushState({ ...history.state, binding, dashboardFocus: focused }, "", url);
      reset(focused);
    }
    inspect(description);
    showFrame(data.kind === "tree" ? data.frames[index] : undefined);
  }
  return (
    <>
      <Show when={focus() !== initial() || initial().fn || initial().trace}>
        <div class={styles.bar}>
          <Show when={focus().bucket}>
            <span>Selected bucket</span>
          </Show>
          <Show when={focus().fn}>
            <code>Function {focus().fn}</code>
          </Show>
          <Show when={focus().trace}>
            <code>Trace {focus().trace}</code>
          </Show>
          <Show when={focus().span}>
            <span>CPU near {focus().span?.service} (time overlap only)</span>
          </Show>
          <Show when={focus() !== initial()}>
            <Button onClick={() => history.back()}>Back</Button>
          </Show>
          <Show when={initial().fn || initial().trace}>
            <Button
              onClick={() => {
                reset(null);
                props.clearFocus?.();
              }}
            >
              Clear {initial().fn ? "function" : "trace"}
            </Button>
          </Show>
        </div>
      </Show>
      <Show when={picked()}>
        <output class={styles.selection}>{picked()}</output>
      </Show>
      <div
        ref={(element) => {
          gridElement = element;
        }}
        class={styles.grid}
        data-panel-grid=""
      >
        <For each={props.dashboard.panels}>
          {(panel) => (
            <Card
              openTrace={props.openTrace}
              layout={layout}
              panel={panel}
              singleRowProfile={singleRowProfile()}
              availableHeight={availableHeight()}
              edit={props.editing === false ? undefined : () => edit(panel)}
              answer={
                source.active && panel.profile
                  ? { loading: false, error: "CPU will be available when recording finishes." }
                  : answers().get(JSON.stringify(queryOf(panel)))
              }
              focus={focus()}
              sandbox={sandbox}
              cursor={cursor}
              selection={selection}
              zoom={props.zoom}
              retry={refresh}
              choose={(data, index, description) => choose(panel, data, index, description)}
              showAllFrames={showAllFrames()}
              onShowAllFrames={setShowAllFrames}
            />
          )}
        </For>
      </div>
      <Show when={editing()} keyed>
        {(panel) => (
          <Session
            dashboard={props.dashboard}
            source={props.source}
            change={props.change}
            initialPanel={panel}
            close={() => edit()}
          />
        )}
      </Show>
      <Show when={frame()} keyed>
        {(chosen) => <ProfileDetails profiles={profiles} frame={chosen} />}
      </Show>
    </>
  );
}
