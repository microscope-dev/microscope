import { createMemo, For, Show } from "solid-js";

import { Heatmap } from "../../charts/Heatmap";
import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import { createLoad } from "../async";
import { columnWindow, type HeatmapAnswer, latencyGrid } from "../lanes";
import { formatWeight } from "../model";
import type { Session } from "../session";
import { SYSCALL_GROUPS } from "../state";
import { Answered } from "./common";

import styles from "../profiler.module.css";

export interface SyscallRow {
  key: string;
  name: string;
  calls: number;
  errors: number;
  totalNs: number;
  p50Ns: number | null;
  p99Ns: number | null;
  maxNs: number;
  bytes: number;
}

export interface SyscallSummaryAnswer {
  calls: number;
  errors: number;
  counted: boolean;
  engine: string | null;
  lost: { dropped: number; unseen: number; capped: number; overflowed: number };
  rows: SyscallRow[];
}

const GROUP_LABELS: Record<(typeof SYSCALL_GROUPS)[number], string> = {
  syscall: "Syscall",
  class: "Class",
  process: "Process",
  thread: "Thread",
  path: "Path",
  site: "Call site",
};

const NUMBER = "minmax(64px, 1fr)";
const ns = (value: number | string | null) =>
  value === null ? "–" : formatWeight(Number(value), "nanoseconds");
const count = (value: number | string | null) => Number(value).toLocaleString("en-US");

export const SYSCALL_COLUMNS: readonly Column<SyscallRow>[] = [
  { id: "name", label: "Name", value: (row) => row.name, width: "minmax(110px, 2fr)" },
  {
    id: "calls",
    label: "Calls",
    value: (row) => row.calls,
    format: count,
    align: "end",
    width: NUMBER,
  },
  {
    id: "errors",
    label: "Errors",
    value: (row) => row.errors,
    format: count,
    align: "end",
    width: NUMBER,
  },
  {
    id: "total",
    label: "Total",
    value: (row) => row.totalNs,
    format: ns,
    align: "end",
    width: NUMBER,
  },
  { id: "p50", label: "p50", value: (row) => row.p50Ns, format: ns, align: "end", width: NUMBER },
  { id: "p99", label: "p99", value: (row) => row.p99Ns, format: ns, align: "end", width: NUMBER },
  { id: "max", label: "Max", value: (row) => row.maxNs, format: ns, align: "end", width: NUMBER },
];

/** Calls that the recorder lost, said plainly, or null when it lost none. */
export function lostCalls(lost: SyscallSummaryAnswer["lost"]): string | null {
  const total = lost.dropped + lost.unseen + lost.capped + lost.overflowed;
  return total > 0 ? `${total.toLocaleString("en-US")} calls were lost while recording` : null;
}

/**
 * The capture's syscalls: a latency heatmap over the whole capture, and a table grouped by
 * call, class, process, thread, path, or site, under the scope's time window and filters.
 */
export function SyscallsPane(props: { session: Session }) {
  const session = props.session;
  const summary = createLoad(
    () => ({ ...session.syscalls(), group: session.query().sg }),
    (params) =>
      session
        .shown()
        .capture.source.query<SyscallSummaryAnswer>("syscallSummary", params)
        .then((answer) => answer.value),
  );
  const heat = createLoad(
    () => ({ ...session.syscalls(true), buckets: 120 }),
    (params) =>
      session
        .shown()
        .capture.source.query<HeatmapAnswer>("syscallHeatmap", params)
        .then((answer) => answer.value),
  );
  const grid = createMemo(() => {
    const now = heat();
    return now.kind === "ready" ? latencyGrid(now.value) : null;
  });

  const pick = (col: number) => {
    const now = heat();
    if (now.kind === "ready") {
      session.set({ range: columnWindow(now.value, col) });
    }
  };

  return (
    <div class={styles.split}>
      <div class={styles.toolbar}>
        <label class={styles.field}>
          Group by
          <select
            value={session.query().sg}
            onChange={(event) =>
              session.set({ sg: event.currentTarget.value as (typeof SYSCALL_GROUPS)[number] })
            }
          >
            <For each={SYSCALL_GROUPS}>
              {(group) => <option value={group}>{GROUP_LABELS[group]}</option>}
            </For>
          </select>
        </label>
        <label class={styles.field}>
          <span class="visually-hidden">Syscall filter</span>
          <input
            type="search"
            placeholder="Filter, such as trace=read,write"
            value={session.query().sf}
            onChange={(event) => session.set({ sf: event.currentTarget.value.trim() })}
          />
        </label>
      </div>
      <Show when={grid()}>
        {(shown) => (
          <Show
            when={shown().rows > 0}
            fallback={<p class={styles.hint}>No timed syscalls match.</p>}
          >
            <div class={styles.heatBox}>
              <Heatmap
                label="Syscall latency over time"
                grid={shown()}
                log
                format={(value) => `${value.toLocaleString("en-US")} calls`}
                onPick={(cell) => pick(cell.col)}
              />
            </div>
          </Show>
        )}
      </Show>
      <Answered state={summary()} label="the syscalls">
        {(answer) => (
          <>
            <p class={styles.facts}>
              <span>{count(answer().calls)} calls</span>
              <span>{count(answer().errors)} failed</span>
              <Show when={answer().engine}>
                {(engine) => <span>recorded with {engine()}</span>}
              </Show>
              <Show when={lostCalls(answer().lost)}>{(lost) => <span>{lost()}</span>}</Show>
            </p>
            <Table
              label="Syscalls"
              rows={answer().rows}
              columns={SYSCALL_COLUMNS}
              exportName="syscalls"
              onActivate={(row) => {
                if (session.query().sg === "syscall") {
                  session.set({ sf: `trace=${row.name}` });
                  session.reveal("syscall-log");
                }
              }}
            />
          </>
        )}
      </Answered>
    </div>
  );
}
