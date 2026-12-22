import { createMemo, createSignal, onCleanup, Show } from "solid-js";

import { createLoad, shown } from "../../profiler/async";
import { usePageKeys } from "../../shell/pageKeys";
import { stamp, zoneName } from "../../time/zone";
import { Button } from "../../ui/Button";
import { EmptyState, ErrorState, LoadingState } from "../../ui/States";
import { copy } from "../../ui/Toast";
import { duration } from "../requests/span";
import { type Scope, sqlReader } from "../sql";
import { type Column, createColumn, Divider } from "./Divider";
import { failed, type Filters, foldedRuns, match, matchLogs, NO_FILTERS, rowsOf } from "./filter";
import { LogList } from "./Logs";
import {
  cutLogs,
  type Line,
  type Log,
  logsSql,
  readLogs,
  readTrace,
  requestTime,
  type Span,
  spansOf,
  spansSql,
  type Trace,
} from "./model";
import { SpanPanel } from "./SpanPanel";
import { Toolbar, type View } from "./Toolbar";
import { type Mark, Waterfall } from "./Waterfall";

import styles from "./trace.module.css";

const PANEL: Column = {
  key: "microscope-trace-panel",
  side: "right",
  usual: () => 370,
  least: 300,
  beside: 420,
};

const count = (n: number, thing: string) =>
  `${n.toLocaleString("en-US")} ${thing}${n === 1 ? "" : "s"}`;

function lineFor(trace: Trace, span: Span): Line {
  const line = trace.lineOf.get(span);
  if (!line) throw new Error(`Span ${span.id} has no row.`);
  return line;
}

function TraceView(props: {
  id: string;
  scope: Scope;
  reader: ReturnType<typeof sqlReader>;
  trace: Trace;
  initial: string | undefined;
  change: ((id: string) => void) | undefined;
}) {
  const { trace, id } = props;
  const loaded = createLoad(
    () => props.scope,
    async (scope, signal) => {
      const rows = await props.reader.read(false, scope, logsSql, signal);
      return { logs: readLogs(rows, trace), cut: cutLogs(rows) };
    },
  );
  const logs = createMemo<readonly Log[]>(() => shown(loaded())?.logs ?? []);

  const opened = lineFor(
    trace,
    trace.spans.find((span) => span.key === props.initial) ?? trace.errors[0] ?? trace.root,
  );
  const [view, setView] = createSignal<View>("waterfall");
  const [tab, setTab] = createSignal("details");
  const [filters, setFilters] = createSignal(NO_FILTERS);
  const [selected, setSelected] = createSignal<Line>(opened);
  const [target, setTarget] = createSignal({ line: opened, center: true });
  const [folded, setFolded] = createSignal<ReadonlySet<Line>>(foldedRuns(trace, null, opened));
  const found = createMemo(() => match(trace, logs(), filters()));
  const rows = createMemo(() => rowsOf(trace, found(), folded()));

  const colors = new Map(trace.services.map(({ name, color }) => [name, color]));
  const color = (service: string) => colors.get(service) ?? "var(--service-0)";
  const bySpan = createMemo(() => {
    const groups = new Map<Span, Log[]>();
    for (const log of logs()) {
      if (!log.span) continue;
      const group = groups.get(log.span);
      if (group) group.push(log);
      else groups.set(log.span, [log]);
    }
    return groups;
  });
  const logsOf = (line: Line) =>
    line.kind === "run"
      ? []
      : spansOf(line)
          .flatMap((span) => bySpan().get(span) ?? [])
          .toSorted((a, b) => a.at - b.at);
  const marks = (line: Line): Mark[] =>
    line.kind === "run"
      ? []
      : [
          ...logsOf(line).map((log) => ({ at: log.at, error: failed(log) })),
          ...spansOf(line).flatMap((span) =>
            span.events.map(({ at, name }) => ({ at, error: name === "exception" })),
          ),
        ];

  function show(line: Line, center: boolean) {
    setSelected(line);
    setTarget({ line, center });
  }
  function filter(next: Filters) {
    const matching = match(trace, logs(), next);
    let line = selected();
    if (matching && !matching.lines.has(line)) {
      const candidates = rowsOf(trace, matching, new Set()).map((row) => row.line);
      line = candidates.find((each) => each.kind === "span" && matching.lines.has(each)) ?? line;
    }
    setFilters(next);
    setFolded(foldedRuns(trace, matching, line));
    show(line, true);
  }
  /** Selects a row, which clears filters that hide it and opens the runs it is in. */
  function select(line: Line, center = false) {
    const hidden = found()?.kept.has(line) === false;
    if (hidden) setFilters(NO_FILTERS);
    const above: Line[] = [];
    for (let each = line.parent; each; each = each.parent) above.push(each);
    if (hidden) setFolded(foldedRuns(trace, null, line));
    else if (above.some((each) => folded().has(each))) {
      setFolded(new Set([...folded()].filter((run) => !above.includes(run))));
    }
    show(line, center || hidden);
    if (line.kind === "span") props.change?.(line.span.key);
  }
  function toggle(line: Line) {
    const next = new Set(folded());
    if (!next.delete(line)) next.add(line);
    setFolded(next);
  }
  function nextError() {
    const at = trace.errors.findIndex((span) => lineFor(trace, span) === selected());
    const span = trace.errors[(at + 1) % trace.errors.length];
    if (!span) return;
    setView("waterfall");
    select(lineFor(trace, span), true);
  }
  usePageKeys("Trace", [{ key: "e", title: "Next error", run: nextError }]);

  let main: HTMLDivElement | undefined;
  const panel = createColumn(PANEL, () => main);

  const matchingLogs = createMemo(() => matchLogs(trace, logs(), filters()));
  const { root } = trace;
  return (
    <div class={styles.trace}>
      <div class={styles.head}>
        <h2>{root.name}</h2>
        <strong>{duration(requestTime(trace))}</strong>
        <Show when={root.http}>
          <span class={styles.muted}>HTTP {root.http}</span>
        </Show>
        <Show when={trace.errors.length > 0}>
          <Button class={styles.errors} title="Next error (E)" onClick={nextError}>
            {count(trace.errors.length, "error")}
          </Button>
        </Show>
        <span class={styles.muted}>
          {trace.truncated ? "First " : ""}
          {count(trace.spans.length, "span")}
        </span>
        <span class={styles.muted}>{count(trace.services.length, "service")}</span>
        <Show when={trace.incomplete && !trace.truncated}>
          <span class={styles.muted}>Incomplete trace</span>
        </Show>
        <span class={[styles.muted, styles.push]}>
          {stamp(trace.epoch)} {zoneName(trace.epoch)}
        </span>
        <Button onClick={() => copy("trace ID", id)}>Copy trace ID</Button>
      </div>
      <Toolbar
        trace={trace}
        view={view()}
        setView={(next) => {
          setView(next);
          setTarget({ line: selected(), center: true });
        }}
        logs={shown(loaded()) ? matchingLogs().length : undefined}
        filters={filters()}
        setFilters={filter}
        matching={found()?.spans.size ?? trace.spans.length}
      />
      <div
        ref={(element) => {
          main = element;
        }}
        class={styles.main}
        style={{ "--panel": `${panel.width()}px` }}
      >
        <Show
          when={view() === "logs"}
          fallback={
            <Waterfall
              trace={trace}
              rows={rows()}
              found={found()}
              folded={folded()}
              selected={selected()}
              target={target()}
              marks={marks}
              color={color}
              select={select}
              open={(span) => select(lineFor(trace, span), true)}
              toggle={toggle}
            />
          }
        >
          <Show
            when={shown(loaded())}
            fallback={((state) =>
              state.kind === "error" ? (
                <ErrorState title="Cannot load logs" error={state.error} />
              ) : (
                <LoadingState label="Loading logs…" />
              ))(loaded())}
          >
            {(all) => (
              <div class={styles.list}>
                <Show when={all().cut}>
                  <div class={styles.none}>First {count(logs().length, "log")}</div>
                </Show>
                <LogList
                  logs={matchingLogs()}
                  selected={(log) =>
                    log.span !== undefined && trace.lineOf.get(log.span) === selected()
                  }
                  select={(log) => log.span && select(lineFor(trace, log.span))}
                  color={color}
                />
              </div>
            )}
          </Show>
        </Show>
        <Divider label="Resize details" class={styles.beforePanel} column={panel} />
        <SpanPanel
          id={id}
          trace={trace}
          scope={props.scope}
          selected={selected()}
          logs={shown(loaded()) ? logsOf(selected()) : undefined}
          color={color}
          tab={tab()}
          setTab={setTab}
          select={select}
        />
      </div>
    </div>
  );
}

/** One request across every service that took part in it. */
export function TraceDetail(props: {
  scope: Scope;
  trace: string;
  span?: string;
  change?: (id: string) => void;
}) {
  const reader = sqlReader();
  onCleanup(reader.dispose);
  // A trace crosses services and environments, so a filter on either would leave holes in it.
  const scope = createMemo(() => {
    const request = { ...props.scope, trace: props.trace };
    delete request.service;
    delete request.environment;
    return request;
  });
  const loaded = createLoad(scope, async (request, signal) => ({
    trace: readTrace(await reader.read(false, request, spansSql, signal)),
  }));
  return (
    <Show
      when={shown(loaded())}
      keyed
      fallback={((state) =>
        state.kind === "error" ? (
          <ErrorState title="Cannot load trace" error={state.error} />
        ) : (
          <LoadingState label="Loading trace…" />
        ))(loaded())}
    >
      {(data) => (
        <Show
          when={data.trace}
          keyed
          fallback={<EmptyState title="No spans for this trace in the selected window" />}
        >
          {(trace) => (
            <TraceView
              id={props.trace}
              scope={scope()}
              reader={reader}
              trace={trace}
              initial={props.span}
              change={props.change}
            />
          )}
        </Show>
      )}
    </Show>
  );
}
