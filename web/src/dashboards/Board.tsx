import { createEffect, createMemo, createSignal, For, onCleanup, onSettled, Show } from "solid-js";

import type { Capture, Input } from "../profiler/source";
import { usePageCommands } from "../shell/pageCommands";
import { Button } from "../ui/Button";
import { Sandbox } from "../visualize/sandbox";
import { Session } from "./editor";
import { type Focus, narrow, pick, profileScope, sqlFocus, waterfallTraces } from "./focus";
import { createLayout, rows as gridRows, type Size } from "./layout";
import {
  type Dashboard,
  type Frame,
  markOf,
  type Panel,
  panelHeight,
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
  layout: ReturnType<typeof createLayout>;
  edit: (() => void) | undefined;
  answer: Answer | undefined;
  focus: Focus;
  sandbox: Sandbox;
  cursor: ReturnType<typeof createTimeCursor>;
  choose: (data: Result, index: number, description: string) => void;
}) {
  const [raw, toggle] = createSignal(false);
  const [preview, setPreview] = createSignal<Size>();
  const height = () => preview()?.height ?? panelHeight(props.panel.view);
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
  const trace = () =>
    groups()?.has(selectedTrace()) ? selectedTrace() : groups()?.keys().next().value;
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
                {data()?.truncated ? " · truncated" : ""}
              </small>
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
                onChange={(e) => selectTrace(e.currentTarget.value)}
              >
                <For each={Array.from(options().keys())}>
                  {(id) => (
                    <option value={id}>
                      {id || "Missing ID"} · {options().get(id)?.length} spans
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
            {data() ? "Stale · " : ""}
            {props.answer?.error}
          </p>
        </Show>
        <Show when={data()}>
          {(result) => (
            <Show when={count()} fallback={<p>No data in this selection.</p>}>
              <Show
                when={explorer()}
                fallback={
                  <Visualization
                    viewportHeight={height()}
                    sandbox={props.sandbox}
                    cursor={props.cursor}
                    data={result()}
                    view={raw() ? (props.panel.profile ? "tree" : "table") : props.panel.view}
                    select={(i, description) => props.choose(result(), i, description)}
                  />
                }
              >
                {(rows) => (
                  <Requests
                    data={rows()}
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
              {markOf(props.panel.view)} · {props.panel.profile ? "CPU by time overlap" : "SQL"}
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
  source: Source;
  dashboard: Dashboard;
  change: (board: Dashboard) => void;
  initialFocus?: Focus;
  clearFocus?: () => void;
  playback?: { live: () => boolean; bindRefresh: (refresh: () => void) => void };
  editing?: boolean;
}) {
  const { source } = props;
  const layout = createLayout(() => props.dashboard, props.change);
  const [editing, edit] = createSignal<Panel>();
  const sandbox = new Sandbox("/visualizer-frame");
  const cursor = createTimeCursor();
  const profiles = createProfiles();
  const sql = sqlReader();
  const [answers, publish] = createSignal(new Map<string, Answer>());
  const initial = props.initialFocus ?? {};
  const [focus, setFocus] = createSignal<Focus>(initial);
  const [selection, inspect] = createSignal("");
  const [frame, showFrame] = createSignal<Frame>();
  const [localLive, follow] = createSignal(source.active ?? false);
  const live = props.playback?.live ?? localLive;
  let opening: Promise<void> | undefined;
  const reads = refreshes(
    async (query, signal) => {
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
        return profiles.read(profileScope(source.scope, focus()), signal);
      }
      if (source.kind === "capture")
        throw new Error("SQL requires a telemetry run or a hosted project");
      const scope = { ...source.scope, ...sqlFocus(query.sql, focus(), source.scope) };
      return sql.read(source.kind === "run", scope, query.sql, signal);
    },
    (next) => {
      if (![...next.values()].some((answer) => answer.data)) {
        inspect("");
        showFrame();
      }
      publish(next);
    },
  );
  const readable = () =>
    source.active
      ? props.dashboard.panels.filter((panel) => !panel.profile)
      : props.dashboard.panels;
  const refresh = () => reads.update(readable(), true);
  props.playback?.bindRefresh(refresh);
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
  createEffect(
    () => [readable(), focus()] as const,
    ([panels, next]) => {
      const bucketChanged =
        previous.bucket?.fromNs !== next.bucket?.fromNs ||
        previous.bucket?.toNs !== next.bucket?.toNs;
      reads.update(panels, (query) =>
        query.profile
          ? bucketChanged || previous.span !== next.span || previous.fn !== next.fn
          : JSON.stringify(sqlFocus(query.sql, previous, source.scope)) !==
            JSON.stringify(sqlFocus(query.sql, next, source.scope)),
      );
      previous = next;
    },
  );
  function reset(next: Focus) {
    setFocus(next);
    inspect("");
    showFrame();
  }
  const binding = crypto.getRandomValues(new Uint32Array(4)).join("-");
  const back = (event: PopStateEvent) => {
    reset(event.state?.binding === binding ? event.state.dashboardFocus : initial);
  };
  const resume = () => {
    if (!document.hidden && live()) refresh();
  };
  onSettled(() => {
    if (props.openTrace && typeof history.state?.dashboardScroll === "number")
      document.querySelector("main")?.scrollTo(0, history.state.dashboardScroll);
    window.addEventListener("popstate", back);
    document.addEventListener("visibilitychange", resume);
    const interval = setInterval(() => {
      if (![...answers().values()].some((a) => a.loading)) resume();
    }, 5000);
    return () => {
      window.removeEventListener("popstate", back);
      document.removeEventListener("visibilitychange", resume);
      clearInterval(interval);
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
      history.pushState({ ...history.state, binding, dashboardFocus: next }, "");
      reset(next);
    }
    inspect(description);
    showFrame(data.kind === "tree" ? data.frames[index] : undefined);
  }
  return (
    <>
      <Show when={!props.playback || focus() !== initial || initial.fn || initial.trace}>
        <div class={styles.bar}>
          <Show when={!props.playback}>
            <strong>{source.name}</strong>
            <Show when={source.scope.machine}>Machine {source.scope.machine}</Show>
            <Show when={source.scope.fromNs && source.scope.toNs}>
              <small>
                {[source.scope.fromNs, source.scope.toNs]
                  .map((ns) =>
                    new Date(Number(BigInt(ns ?? 0) / 1000000n))
                      .toISOString()
                      .replace("T", " ")
                      .replace(".000Z", "Z"),
                  )
                  .join(" → ")}
              </small>
            </Show>
          </Show>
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
            <span>CPU near {focus().span?.service} · time overlap only</span>
          </Show>
          <Show when={focus() !== initial}>
            <Button onClick={() => history.back()}>Back</Button>
          </Show>
          <Show when={initial.fn || initial.trace}>
            <Button onClick={props.clearFocus}>Clear {initial.fn ? "function" : "trace"}</Button>
          </Show>
          <Show when={!props.playback}>
            <span class={styles.space} />
            <Show when={source.kind !== "capture"}>
              <label>
                <input
                  type="checkbox"
                  checked={live()}
                  onChange={(e) => follow(e.currentTarget.checked)}
                />{" "}
                Live · 5s
              </label>
            </Show>
            <Button onClick={refresh}>Refresh</Button>
          </Show>
        </div>
      </Show>
      <Show when={selection()}>
        <output class={styles.selection}>{selection()}</output>
      </Show>
      <div class={styles.grid} data-panel-grid="">
        <For each={props.dashboard.panels}>
          {(panel) => (
            <Card
              openTrace={props.openTrace}
              layout={layout}
              panel={panel}
              edit={props.editing === false ? undefined : () => edit(panel)}
              answer={
                source.active && panel.profile
                  ? { loading: false, error: "CPU will be available when recording finishes." }
                  : answers().get(JSON.stringify(queryOf(panel)))
              }
              focus={focus()}
              sandbox={sandbox}
              cursor={cursor}
              choose={(data, index, description) => choose(panel, data, index, description)}
            />
          )}
        </For>
      </div>
      <Show when={editing()} keyed>
        {(panel) => (
          <Session
            dashboard={props.dashboard}
            source={source}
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
