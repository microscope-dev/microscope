import { createMemo, For, onCleanup, Show } from "solid-js";

import { Visualization } from "../../dashboards/Visualization";
import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import { Sandbox } from "../../visualize/sandbox";
import { createLoad } from "../async";
import { columnWindow, type HeatmapAnswer, heatmapRows } from "../lanes";
import { formatWeight } from "../model";
import { type Session, SYSCALL_GROUPS } from "../session";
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
  lost: { dropped: number; unseen: number; capped: number; overflowed: number; skipped: number };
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

const SYSCALL_COLUMNS: readonly Column<SyscallRow>[] = [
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
function lostCalls(lost: SyscallSummaryAnswer["lost"]): string | null {
  const total = lost.dropped + lost.unseen + lost.capped + lost.overflowed + lost.skipped;
  return total > 0 ? `${total.toLocaleString("en-US")} calls were lost while recording` : null;
}

/**
 * The capture's syscalls: a latency heatmap over the whole capture, and a table grouped by
 * call, class, process, thread, path, or site, under the scope's time window and filters.
 */
export function SyscallsPane(props: { session: Session; onLog: () => void }) {
  const session = props.session;
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());

  const summary = createLoad(
    () => ({ ...session.syscalls(), group: session.query().group }),
    (params) =>
      session
        .captureFor(params)
        .source.query<SyscallSummaryAnswer>("syscallSummary", params)
        .then((answer) => answer.value),
  );
  const heat = createLoad(
    () => ({ ...session.syscalls(true), buckets: 120 }),
    (params) =>
      session
        .captureFor(params)
        .source.query<HeatmapAnswer>("syscallHeatmap", params)
        .then((answer) => answer.value),
  );
  const heatData = createMemo(() => {
    const now = heat();
    return now.kind === "ready" ? heatmapRows(now.value) : null;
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
            value={session.query().group}
            onChange={(event) =>
              session.set({ group: event.currentTarget.value as (typeof SYSCALL_GROUPS)[number] })
            }
          >
            <For each={SYSCALL_GROUPS}>
              {(group) => <option value={group}>{GROUP_LABELS[group]}</option>}
            </For>
          </select>
        </label>
      </div>
      <Show when={heatData()}>
        {(shown) => (
          <Show
            when={shown().rows.rows.length > 0}
            fallback={<p class={styles.hint}>No timed syscalls match.</p>}
          >
            <div class={styles.heatBox} role="region" aria-label="Syscall latency over time">
              <Visualization
                sandbox={sandbox}
                data={shown().rows}
                view="heatmap"
                viewportHeight={200}
                select={(index) => {
                  const col = shown().cols[index];
                  if (col !== undefined) pick(col);
                }}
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
                if (session.query().group === "syscall") {
                  session.set({ filter: `trace=${row.name}` });
                  props.onLog();
                }
              }}
            />
          </>
        )}
      </Answered>
    </div>
  );
}
