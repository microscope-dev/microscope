import type { JSX } from "@solidjs/web";
import { createMemo, createSignal, For, onCleanup, Show } from "solid-js";

import { errorMessage } from "../../auth/errors";
import { createLoad, shown } from "../../profiler/async";
import { stamp, zoneName } from "../../time/zone";
import { Sandbox } from "../../visualize/sandbox";
import { profileScope } from "../focus";
import { createProfiles } from "../profiles";
import { duration } from "../requests/span";
import { type Scope, sqlReader } from "../sql";
import { Visualization } from "../Visualization";
import { logsSql, type Span, spansSql, waterfall } from "./waterfall";

import styles from "./trace.module.css";

type Reader = ReturnType<typeof sqlReader>;
type Trace = NonNullable<ReturnType<typeof waterfall>>;

function Query<T extends object>(props: {
  read: (signal: AbortSignal) => Promise<T>;
  children: (data: T) => JSX.Element;
}) {
  const state = createLoad(
    () => true,
    (_, signal) => props.read(signal),
  );
  const queryStatus = () => {
    const current = state();
    return current.kind === "error" ? errorMessage(current.error) : "Loading…";
  };
  return (
    <Show when={shown(state())} keyed fallback={<span role="status">{queryStatus()}</span>}>
      {props.children}
    </Show>
  );
}

function Nearby(props: { scope: Scope; span: Span; start: bigint }) {
  const { span, start } = props;
  const profiles = createProfiles();
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => {
    profiles.dispose();
    sandbox.dispose();
  });
  const scope = profileScope(props.scope, {
    span: {
      service: span.service,
      fromNs: String(span.start),
      toNs: String(span.start + span.duration),
    },
  });
  return (
    <Show
      when={span.service && BigInt(scope.fromNs ?? "0") < BigInt(scope.toNs ?? "0")}
      fallback="No service or sample window for this span."
    >
      <div class={styles.muted}>
        {span.service}, +{duration(span.start - start)} to +
        {duration(span.start + span.duration - start)}. Samples overlap this span in time and may
        include other requests.
      </div>
      <Query read={(signal) => profiles.read(scope, signal)}>
        {(tree) => (
          <>
            <Show when={tree.truncated || tree.resolution === "coarse"}>
              Partial or coarse CPU coverage.
            </Show>
            <Show
              when={tree.frames.length}
              fallback={<div role="status">No CPU samples in this window.</div>}
            >
              <Visualization sandbox={sandbox} data={tree} view="flame" select={() => {}} />
            </Show>
          </>
        )}
      </Query>
    </Show>
  );
}

function status(span: Span) {
  if (span.http) return `HTTP ${span.http}`;
  return span.status === "unset" ? "" : span.status;
}

function Waterfall(props: {
  scope: Scope;
  reader: Reader;
  trace: Trace;
  initial: string | undefined;
  change: ((id: string) => void) | undefined;
}) {
  const { trace, scope, reader } = props;
  const { root, spans, start, error, services } = trace;
  const [selected, select] = createSignal(
    spans.find((s) => s.id === props.initial) ?? error ?? root,
  );
  const [tab, setTab] = createSignal("Attributes");
  const percent = (ns: bigint) => (100 * Number(ns)) / Number(trace.duration || 1n);
  const ms = Number(trace.duration) / 1e6;
  let errorRow: HTMLButtonElement | undefined;
  function inspect(span: Span) {
    select(span);
    props.change?.(span.id);
  }
  function jump() {
    if (!error) return;
    inspect(error);
    setTab("Logs");
    errorRow?.focus();
  }
  return (
    <>
      <div class={styles.row}>
        <h2 class={styles.name}>{root.name}</h2>
        <span
          class={root.error ? styles.bad : root.http.startsWith("4") ? styles.muted : styles.ok}
        >
          {status(root)}
        </span>
        <strong class={styles.push}>{duration(trace.duration)}</strong>
      </div>
      <div class={styles.row}>
        <span class={styles.muted}>
          {stamp(start)} {zoneName(start)}, {spans.length} {spans.length === 1 ? "span" : "spans"},{" "}
          {services} {services === 1 ? "service" : "services"}
        </span>
        <Show when={error}>
          <button type="button" class={styles.link} onClick={jump}>
            Jump to first error
          </button>
        </Show>
        <Show when={trace.truncated || trace.incomplete}>
          <span class={styles.muted}>
            {trace.truncated ? "Span results truncated" : "Incomplete trace"}
          </span>
        </Show>
      </div>
      <div class={styles.card}>
        <div class={styles.row}>
          <h2>Request waterfall</h2>
          <span class={styles.push}>
            {start === root.start && !trace.incomplete
              ? "Elapsed since request start"
              : "Elapsed since first recorded span"}
          </span>
        </div>
        <div class={styles.scroll} data-chart-scroll="">
          <div class={styles.axis}>
            <span>Operation</span>
            <span class={styles.scale}>
              <For each={[0, 1, 2, 3, 4]}>
                {(i) => (
                  <span style={{ left: `${i * 25}%` }}>
                    {Number(((ms * i) / 4).toPrecision(3))}
                  </span>
                )}
              </For>
            </span>
            <span>ms</span>
          </div>
          <For each={spans}>
            {(span) => (
              <button
                type="button"
                ref={(el) => {
                  if (span === error) errorRow = el;
                }}
                class={styles.span}
                aria-pressed={selected() === span ? "true" : "false"}
                onClick={() => inspect(span)}
                title={`${span.service}, ${span.name}, +${duration(span.start - start)}`}
              >
                <span
                  class={styles.name}
                  style={{ "padding-left": `${Math.min(7, span.depth) * 10}px` }}
                >
                  {span.depth ? "└ " : ""}
                  <span class={span.error ? styles.bad : undefined}>
                    {span.error ? "! " : ""}
                    {span.name}
                  </span>
                </span>
                <span class={styles.timing}>
                  <b
                    style={{
                      left: `${percent(span.start - start)}%`,
                      width: `${percent(span.duration)}%`,
                      background: span.error
                        ? "var(--status-err)"
                        : span === root
                          ? "var(--accent)"
                          : undefined,
                    }}
                  />
                </span>
                <span>{duration(span.duration)}</span>
              </button>
            )}
          </For>
        </div>
        <div class={styles.inspect}>
          <div class={styles.row}>
            <strong>{selected().name}</strong>
            <span class={styles.muted}>{selected().service}</span>
            <span class={styles.push}>
              <span class={selected().error ? styles.bad : undefined}>
                {selected().message || status(selected()) || duration(selected().duration)}
              </span>
            </span>
          </div>
          <div class={styles.tabs}>
            <For each={["Attributes", "Logs", "Nearby CPU"]}>
              {(label) => (
                <button
                  type="button"
                  aria-pressed={tab() === label ? "true" : "false"}
                  onClick={() => setTab(label)}
                >
                  {label}
                </button>
              )}
            </For>
          </div>
          <Show when={selected()} keyed>
            {(span) => (
              <>
                <Show when={tab() === "Attributes"}>
                  <dl class={styles.fields}>
                    <Show when={span.service}>
                      <dt>Service</dt>
                      <dd>{span.service}</dd>
                    </Show>
                    <dt>Start</dt>
                    <dd>+{duration(span.start - start)}</dd>
                    <dt>Duration</dt>
                    <dd>
                      {duration(span.duration)}
                      {trace.duration ? ` (${Math.round(percent(span.duration))}% of trace)` : ""}
                    </dd>
                    <dt>Trace ID</dt>
                    <dd>{scope.trace}</dd>
                    <dt>Span ID</dt>
                    <dd>{span.id}</dd>
                    <Show when={span.kind}>
                      <dt>Kind</dt>
                      <dd>{span.kind}</dd>
                    </Show>
                    <Show when={span.status && span.status !== "unset"}>
                      <dt>Status</dt>
                      <dd>{span.status}</dd>
                    </Show>
                  </dl>
                </Show>
                <Show when={tab() === "Logs"}>
                  <Query read={(signal) => reader.read(false, scope, logsSql(span.id), signal)}>
                    {(logs) => (
                      <>
                        <For each={logs.rows.slice(0, 200)} fallback="No logs for this span.">
                          {(row) => {
                            const offset = BigInt(String(row[0])) - start;
                            return (
                              <div class={styles.log}>
                                {offset >= 0n ? "+" : ""}
                                {duration(offset)}{" "}
                                <span
                                  class={
                                    row[1] === "error" || row[1] === "fatal"
                                      ? styles.bad
                                      : styles.muted
                                  }
                                >
                                  {String(row[1]).toUpperCase()}
                                </span>{" "}
                                {String(row[2])}
                              </div>
                            );
                          }}
                        </For>
                        <Show when={logs.truncated || logs.rows.length > 200}>
                          Log results truncated.
                        </Show>
                      </>
                    )}
                  </Query>
                </Show>
                <Show when={tab() === "Nearby CPU"}>
                  <Nearby scope={scope} span={span} start={start} />
                </Show>
              </>
            )}
          </Show>
        </div>
      </div>
    </>
  );
}

export function TraceDetail(props: {
  scope: Scope;
  trace: string;
  span?: string;
  change?: (id: string) => void;
  back: () => void;
}) {
  const reader = sqlReader();
  onCleanup(reader.dispose);
  const scope = createMemo(() => {
    const request = { ...props.scope, trace: props.trace };
    // A trace crosses services and environments, so a filter on either would leave holes in it.
    delete request.service;
    delete request.environment;
    return request;
  });
  return (
    <div class={styles.trace}>
      <Show when={scope()} keyed>
        {(request) => (
          <Query
            read={async (signal) => ({
              trace: waterfall(await reader.read(false, request, spansSql, signal)),
            })}
          >
            {(data) => (
              <Show
                when={data.trace}
                keyed
                fallback="No spans for this trace in the selected window."
              >
                {(trace) => (
                  <Waterfall
                    scope={request}
                    reader={reader}
                    trace={trace}
                    initial={props.span}
                    change={props.change}
                  />
                )}
              </Show>
            )}
          </Query>
        )}
      </Show>
      <div class={styles.row}>
        <button type="button" class={styles.link} onClick={() => props.back()}>
          ‹ Back to requests
        </button>
      </div>
    </div>
  );
}
