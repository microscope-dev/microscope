import { createMemo, createSignal } from "solid-js";

import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import { createLoad } from "../async";
import { formatChange, formatWeight, type FunctionsAnswer, percent, shareChange } from "../model";
import type { Session } from "../session";
import { Answered } from "./common";

import styles from "../profiler.module.css";

export interface FunctionRow {
  /** The function, or with Group by line, the function and its line. */
  name: string;
  file: string | null;
  own: number;
  total: number;
  /** Diff only: this function's change in share of total time, in percentage points. */
  change: number | null;
}

/** Number columns stay narrow so a half-width pane fits every column. */
const NUMBER = "minmax(64px, 1fr)";
// Room for the widest change, "−100.0 pts", which an even share of a narrow pane cuts off.
const CHANGE = "minmax(88px, 1fr)";

/** The functions whose names contain the search, heaviest self time first. */
export function functionRows(answer: FunctionsAnswer, search: string): FunctionRow[] {
  const needle = search.trim().toLowerCase();
  const baseWeight = answer.base?.weight ?? null;
  return answer.rows
    .flatMap((row): FunctionRow[] => {
      const key = answer.keys[row.key];
      if (!key || (needle !== "" && !key.name.toLowerCase().includes(needle))) {
        return [];
      }
      return [
        {
          name: key.name,
          file: key.file,
          own: row.own,
          total: row.total,
          change:
            baseWeight === null
              ? null
              : shareChange(row.total, answer.weight, row.baseTotal, baseWeight),
        },
      ];
    })
    .toSorted((a, b) => b.own - a.own || b.total - a.total || a.name.localeCompare(b.name));
}

/** The table's columns; a comparison adds each function's change in share. */
export function functionColumns(
  answer: FunctionsAnswer | null,
  unit: string,
): Column<FunctionRow>[] {
  const whole = answer?.weight ?? 0;
  const weight = (value: number | string | null) => formatWeight(Number(value), unit);
  const share = (value: number | string | null) => percent(Number(value), whole);
  return [
    { id: "name", label: "Function", value: (row) => row.name, width: "minmax(120px, 3fr)" },
    {
      id: "self",
      label: "Self",
      value: (row) => row.own,
      format: weight,
      align: "end",
      width: NUMBER,
    },
    {
      id: "self-share",
      label: "Self %",
      value: (row) => row.own,
      format: share,
      align: "end",
      width: NUMBER,
    },
    {
      id: "total",
      label: "Total",
      value: (row) => row.total,
      format: weight,
      align: "end",
      width: NUMBER,
    },
    {
      id: "total-share",
      label: "Total %",
      value: (row) => row.total,
      format: share,
      align: "end",
      width: NUMBER,
    },
    ...(answer?.base
      ? [
          {
            id: "change",
            label: "Change",
            value: (row: FunctionRow) => row.change,
            format: (value: number | string | null) => formatChange(Number(value)),
            align: "end" as const,
            width: CHANGE,
          },
        ]
      : []),
  ];
}

/** Top Functions: a sortable table; opening a row shows its callers and callees below it. */
export function FunctionsPane(props: { session: Session; onSelect: (name: string) => void }) {
  const session = props.session;
  const [search, setSearch] = createSignal("");
  const state = createLoad(
    () => session.params(),
    (params) =>
      session
        .captureFor(params)
        .source.query<FunctionsAnswer>("profileFunctions", params)
        .then((answer) => answer.value),
  );
  const unit = () => session.shown().capture.summary.unit;

  const columns = createMemo(() => {
    const now = state();
    return functionColumns(now.kind === "ready" ? now.value : now.last, unit());
  });

  return (
    <div class={styles.split}>
      <label class={styles.field}>
        Search functions
        <input type="search" value={search()} onInput={(e) => setSearch(e.currentTarget.value)} />
      </label>
      <Answered state={state()} label="the functions">
        {(answer) => (
          <>
            <p class={styles.hint}>
              Double-click a function, or press Enter, for its callers and callees.
            </p>
            <Table
              label="Top functions"
              rows={functionRows(answer(), search())}
              columns={columns()}
              exportName="functions"
              onActivate={(row) => props.onSelect(row.name)}
            />
          </>
        )}
      </Answered>
    </div>
  );
}
