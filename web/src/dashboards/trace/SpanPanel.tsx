import { createMemo, For, Match, Show, Switch } from "solid-js";

import { Tabs } from "../../ui/Tabs";
import { copy } from "../../ui/Toast";
import type { Attributes } from "../model";
import { duration } from "../requests/span";
import type { Scope } from "../sql";
import { SpanLogs } from "./Logs";
import { gaps, type Happening, type Line, type Log, type RunLine, type SpanLine } from "./model";
import type { Trace } from "./model";
import { since } from "./ruler";
import { SpanCpu } from "./SpanCpu";

import styles from "./trace.module.css";

type Field = readonly [name: string, value: string];

/** Longer values, such as stack traces and queries, go below their names. */
const SHORT = 80;

function Fields(props: { values: readonly Field[] }) {
  return (
    <dl>
      <For each={props.values}>
        {([name, value]) => (
          <div class={value.length > SHORT || value.includes("\n") ? styles.long : undefined}>
            <dt>
              <For each={name.split(/(?<=[._])/u)}>
                {(part) => (
                  <>
                    {part}
                    <wbr />
                  </>
                )}
              </For>
            </dt>
            <dd>
              <span>{value}</span>
              <button type="button" aria-label={`Copy ${name}`} onClick={() => copy(name, value)}>
                Copy
              </button>
            </dd>
          </div>
        )}
      </For>
    </dl>
  );
}

function Group(props: { title: string; values: readonly Field[] }) {
  return (
    <Show when={props.values.length > 0}>
      <section aria-label={props.title}>
        <h3>{props.title}</h3>
        <Fields values={props.values} />
      </section>
    </Show>
  );
}

function Happened(props: { event: Happening }) {
  return (
    <section aria-label={props.event.name}>
      <h3>
        {props.event.name} at {since(props.event.at)}
      </h3>
      <Fields values={Object.entries(props.event.attrs)} />
    </section>
  );
}

function Details(props: { trace: string; line: SpanLine }) {
  const { span, caller, parent } = props.line;
  const above = parent?.kind === "run" ? parent.parent : parent;
  const differs = (attrs: Attributes) =>
    Object.entries(attrs).filter(([name, value]) => span.attrs[name] !== value);
  const own = Object.entries(span.attrs);
  return (
    <>
      <Show when={own.length > 0} fallback={<div class={styles.none}>No attributes</div>}>
        <Fields values={own} />
      </Show>
      <For each={[...(caller?.events ?? []), ...span.events]}>
        {(event) => <Happened event={event} />}
      </For>
      <Show when={caller}>
        {(call) => (
          <Group
            title={`Call from ${call().service}`}
            values={[
              [`Time in ${span.service}`, duration(span.duration)],
              ["Time outside it", duration(Math.max(0, call().duration - span.duration))],
              ...differs(call().attrs),
            ]}
          />
        )}
      </Show>
      <Group title="Service" values={Object.entries(span.resource)} />
      <Group
        title="IDs"
        values={[
          ["Span", span.id],
          ...(caller ? [["Caller", caller.id] as const] : []),
          ...(above?.kind === "span" ? [["Parent", above.span.id] as const] : []),
          ["Trace", props.trace],
        ]}
      />
    </>
  );
}

function SpanView(props: {
  id: string;
  trace: Trace;
  line: SpanLine;
  scope: Scope;
  logs: readonly Log[] | undefined;
  color: string;
  tab: string;
  setTab: (tab: string) => void;
}) {
  const { line } = props;
  const { span, caller } = line;
  const thrown = [...span.events, ...(caller?.events ?? [])].find(
    ({ attrs }) => attrs["exception.message"],
  );
  const problem = line.error
    ? span.message || caller?.message || thrown?.attrs["exception.message"]
    : "";
  return (
    <>
      <div class={styles.about}>
        <h2>{span.name}</h2>
        <div class={styles.source}>
          <i class={styles.square} style={{ background: props.color }} />
          {span.service}
          <span class={styles.muted}>{caller ? `called by ${caller.service}` : span.kind}</span>
        </div>
        <div class={styles.mono}>
          {duration(line.duration)} <span class={styles.muted}>at {since(line.start)}</span>
        </div>
        <For each={gaps(span)}>{(note) => <div>{note}</div>}</For>
      </div>
      <Show when={problem}>
        <div class={styles.problem}>{problem}</div>
      </Show>
      <Tabs
        label="Span"
        fill
        tabs={[
          { id: "details", label: "Details" },
          { id: "logs", label: props.logs?.length ? `Logs ${props.logs.length}` : "Logs" },
          { id: "cpu", label: "CPU" },
        ]}
        selected={props.tab}
        onSelect={props.setTab}
      >
        <Switch>
          <Match when={props.tab === "details"}>
            <Details trace={props.id} line={line} />
          </Match>
          <Match when={props.tab === "logs"}>
            <Show when={props.logs} fallback={<div class={styles.none}>Loading…</div>}>
              {(logs) => <SpanLogs logs={logs()} />}
            </Show>
          </Match>
          <Match when={props.tab === "cpu"}>
            <SpanCpu scope={props.scope} epoch={props.trace.epoch} span={span} />
          </Match>
        </Switch>
      </Tabs>
    </>
  );
}

/** The attribute that tells the calls of a run apart, if there is one. */
function telling(run: RunLine): string | undefined {
  const [first] = run.children;
  return Object.keys(first?.span.attrs ?? {}).find((name) =>
    run.children.some((line) => line.span.attrs[name] !== first?.span.attrs[name]),
  );
}

function RunView(props: { run: RunLine; color: string; select: (line: Line) => void }) {
  const { run } = props;
  const name = telling(run);
  return (
    <>
      <div class={styles.about}>
        <h2>
          {run.name} ×{run.children.length}
        </h2>
        <div class={styles.source}>
          <i class={styles.square} style={{ background: props.color }} />
          {run.service}
        </div>
        <div class={styles.mono}>
          {duration(run.duration)}{" "}
          <span class={styles.muted}>{run.sequential ? "one after another" : "overlapping"}</span>
        </div>
      </div>
      <div class={styles.calls}>
        <For each={run.children}>
          {(line, i) => (
            <button type="button" onClick={() => props.select(line)}>
              <span class={line.error ? styles.bad : undefined}>
                {(name && line.span.attrs[name]) || `#${i() + 1}`} {line.span.message}
              </span>
              <span class={styles.muted}>{duration(line.duration)}</span>
            </button>
          )}
        </For>
      </div>
    </>
  );
}

export function SpanPanel(props: {
  id: string;
  trace: Trace;
  scope: Scope;
  selected: Line;
  /** The selected row's logs, once they have loaded. */
  logs: readonly Log[] | undefined;
  color: (service: string) => string;
  tab: string;
  setTab: (tab: string) => void;
  select: (line: Line) => void;
}) {
  const span = createMemo(() => (props.selected.kind === "span" ? props.selected : null));
  const run = createMemo(() => (props.selected.kind === "run" ? props.selected : null));
  return (
    <section class={styles.panel} aria-label="Selection">
      <Show when={span()} keyed>
        {(line) => (
          <SpanView
            id={props.id}
            trace={props.trace}
            line={line}
            scope={props.scope}
            logs={props.logs}
            color={props.color(line.service)}
            tab={props.tab}
            setTab={props.setTab}
          />
        )}
      </Show>
      <Show when={run()} keyed>
        {(line) => <RunView run={line} color={props.color(line.service)} select={props.select} />}
      </Show>
    </section>
  );
}
