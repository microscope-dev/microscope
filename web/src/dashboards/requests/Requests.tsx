import { createMemo, createSignal, For, onSettled, Show } from "solid-js";

import type { TimeSelection, WindowNs } from "../../time/drag";
import { clock, zoneName } from "../../time/zone";
import type { Rows } from "../model";
import { type Filters, matching, metrics, type RequestRow, requests } from "./overview";
import { Scatter } from "./Scatter";
import { duration } from "./span";

import styles from "./requests.module.css";

const defaults: Filters = { endpoint: "", errors: false };
const rowHeight = 34;

function Metric(props: {
  label: string;
  value: string | number;
  trend: number[];
  error?: boolean;
}) {
  const heights = createMemo(() => {
    const max = Math.max(1, ...props.trend);
    return props.trend.map((h) => (28 * h) / max);
  });
  return (
    <div class={`${styles.card} ${styles.metric}`}>
      <div>
        <small>{props.label}</small>
        <b>{props.value}</b>
      </div>
      <svg
        viewBox="0 0 150 30"
        preserveAspectRatio="none"
        aria-hidden="true"
        class={props.error ? styles.red : styles.blue}
      >
        <For each={heights()}>
          {(h, i) => <rect x={i() * 10} y={30 - h} width="7" height={h} fill="currentColor" />}
        </For>
      </svg>
    </div>
  );
}

export function Requests(props: {
  data: Rows;
  open: (trace: string, span: string) => void;
  selection: TimeSelection;
  zoom: (window: WindowNs) => void;
}) {
  const data = createMemo(() => requests(props.data));
  const saved = history.state?.requests;
  const [filters, setFilters] = createSignal<Filters>({ ...defaults, ...saved?.filters });
  const [log, setLog] = createSignal<boolean>(saved?.log ?? true);
  const [sort, setSort] = createSignal<string>(saved?.sort ?? "Slowest");
  const [offset, setOffset] = createSignal<number>(saved?.offset ?? 0);
  const [focus, highlight] = createSignal<RequestRow>();
  const visible = createMemo(() => matching(data().rows, filters()));
  const totals = createMemo(() => metrics(visible(), data().window));
  const sorted = createMemo(() =>
    sort() === "Slowest"
      ? visible().toSorted((a, b) => b.duration - a.duration)
      : visible().toSorted((a, b) => Number(b.ts - a.ts)),
  );
  const chosen = createMemo(
    () =>
      focus() ??
      visible().find((r) => r.trace === saved?.trace && r.span === saved?.span) ??
      sorted()[0],
  );
  const first = createMemo(() => Math.max(0, Math.floor(offset() / rowHeight) - 8));
  const shown = createMemo(() => sorted().slice(first(), first() + 24));
  let list: HTMLDivElement | undefined;
  let pending: ReturnType<typeof setTimeout> | undefined;
  function save(changes: object) {
    clearTimeout(pending);
    const state = history.state;
    history.replaceState({ ...state, requests: { ...state?.requests, ...changes } }, "");
  }
  function scroll(top: number) {
    setOffset(top);
    clearTimeout(pending);
    pending = setTimeout(() => save({ offset: top }), 500);
  }
  onSettled(() => {
    if (list) list.scrollTop = offset();
    return () => clearTimeout(pending);
  });
  function update(change: Partial<Filters>, order = sort()) {
    const next = { ...filters(), ...change };
    setFilters(next);
    setSort(order);
    setOffset(0);
    if (list) list.scrollTop = 0;
    save({ filters: next, sort: order, offset: 0 });
  }
  function open(row: RequestRow) {
    save({ trace: row.trace, span: row.span, offset: list?.scrollTop ?? 0 });
    props.open(row.trace, row.span);
  }
  return (
    <div class={styles.requests}>
      <Show when={props.data.truncated}>
        <div role="status">
          Showing only the latest {data().rows.length.toLocaleString()} server requests. Narrow the
          time range for complete results.
        </div>
      </Show>
      <div class={styles.controls}>
        <select
          aria-label="Endpoint"
          value={filters().endpoint}
          onChange={(e) => update({ endpoint: e.currentTarget.value })}
        >
          <option value="">All endpoints</option>
          <For each={data().endpoints}>
            {(name) => (
              <option value={name} selected={name === filters().endpoint}>
                {name}
              </option>
            )}
          </For>
        </select>
        <label>
          <input
            type="checkbox"
            checked={filters().errors}
            onChange={(e) => update({ errors: e.currentTarget.checked })}
          />{" "}
          Errors only
        </label>
        <label class={styles.push}>
          <input
            type="checkbox"
            checked={log()}
            onChange={(e) => {
              const next = e.currentTarget.checked;
              setLog(next);
              save({ log: next, offset: offset() });
            }}
          />{" "}
          Log scale
        </label>
      </div>
      <div class={styles.metrics}>
        <Metric label="Requests" value={totals().count} trend={totals().bins.map((b) => b.count)} />
        <Metric
          label="Errors"
          value={totals().errors}
          trend={totals().bins.map((b) => b.errors)}
          error
        />
        <Metric
          label="p95 latency"
          value={totals().count ? duration(totals().p95) : "—"}
          trend={totals().bins.map((b) => b.p95)}
        />
      </div>
      <Scatter
        rows={visible()}
        log={log()}
        window={data().window}
        chosen={chosen()}
        selection={props.selection}
        zoom={props.zoom}
        open={open}
      />
      <section class={styles.card}>
        <div class={styles.row}>
          <h2>
            {sorted().length} matching {sorted().length === 1 ? "request" : "requests"}
          </h2>
          <select
            aria-label="Sort requests"
            class={styles.push}
            value={sort()}
            onChange={(e) => update({}, e.currentTarget.value)}
          >
            <option>Slowest</option>
            <option selected={sort() === "Newest"}>Newest</option>
          </select>
        </div>
        <div
          class={styles.list}
          data-chart-scroll=""
          role="region"
          aria-label="Matching requests"
          ref={(el) => {
            list = el;
          }}
          onScroll={(e) => scroll(e.currentTarget.scrollTop)}
        >
          <div
            style={{
              height: `${sorted().length * rowHeight}px`,
              "padding-top": `${first() * rowHeight}px`,
            }}
          >
            <For each={shown()}>
              {(row) => (
                <button
                  type="button"
                  class={styles.entry}
                  data-request={row.span}
                  aria-current={chosen() === row ? "true" : undefined}
                  style={{ height: `${rowHeight}px` }}
                  title={`${row.name} · ${row.service} · ${clock(row.ts, 12)} ${zoneName(row.ts)}`}
                  onFocus={() => highlight(row)}
                  onBlur={() => highlight()}
                  onPointerEnter={() => highlight(row)}
                  onPointerLeave={() => highlight()}
                  onClick={() => open(row)}
                >
                  <time>{clock(row.ts)}</time>
                  <span>{row.name}</span>
                  <span
                    class={
                      row.outcome === "error"
                        ? styles.red
                        : row.outcome === "success"
                          ? styles.ok
                          : undefined
                    }
                  >
                    {row.status}
                  </span>
                  <strong>{duration(row.duration)}</strong>
                  <i>›</i>
                </button>
              )}
            </For>
          </div>
          <Show when={sorted().length === 0}>
            No requests here.{" "}
            <button type="button" onClick={() => update(defaults)}>
              Clear filters
            </button>
          </Show>
        </div>
      </section>
    </div>
  );
}
