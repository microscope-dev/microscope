import type { JSX } from "@solidjs/web";
import { createEffect, createSignal, For, lazy, Loading, Show } from "solid-js";

import { getJson, isRecord } from "../../api";
import { Button } from "../../ui/Button";
import type { Source } from "../Board";
import type { Cell, Column, Rows, View } from "../model";
import type { Fit, Projection } from "../packages/project";
import { sqlCatalog } from "../validate";
import { cellText } from "../Visualization";
import { guides, needs } from "./guide";

import styles from "./editor.module.css";

const SqlEditor = lazy(() => import("./SqlEditor"), { export: "SqlEditor" });

export interface Catalog {
  tables: { name: string; columns: { name: string; type: string; description: string }[] }[];
  functions: { name: string; signature: string }[];
  examples: { title: string; sql: string }[];
}

export const defaultSql = "SELECT ts, severity, body FROM logs ORDER BY ts DESC LIMIT 50";

function unit(table: string, name: string, type: string) {
  if (type === "timestamp" || type === "duration") return " (ns)";
  if (name === "value" && (table === "metrics" || table === "histograms"))
    return " (see unit column)";
  return "";
}

export const label = (id: string) =>
  id.includes("/") ? id : `${id[0]?.toUpperCase()}${id.slice(1)}`;

export function Icon(props: { projection: Projection | undefined }) {
  return (
    <svg
      viewBox="0 0 16 16"
      width="18"
      height="18"
      fill="none"
      stroke="currentColor"
      stroke-width="1.5"
      aria-hidden="true"
    >
      <path d={props.projection ? guides[props.projection].icon : "M3 8h10"} />
    </svg>
  );
}

export function Query(props: {
  source: Source;
  value: string;
  choose: (sql: string) => void;
  run: () => void;
  children: JSX.Element;
}) {
  const [catalog, set] = createSignal<Catalog | null>(null);
  const [error, fail] = createSignal("");
  createEffect(
    () => props.source,
    (source) => {
      set(null);
      fail("");
      const controller = new AbortController();
      const { signal } = controller;
      const schema = source.kind === "run" ? getJson("/api/run/schema", { signal }) : sqlCatalog();
      schema
        .then((value) => {
          if (!isRecord(value) || !Array.isArray(value.tables) || !Array.isArray(value.examples))
            throw new Error("Invalid schema");
          if (signal.aborted) return null;
          return set({
            tables: value.tables,
            examples: value.examples,
            functions: Array.isArray(value.functions) ? value.functions : [],
          });
        })
        .catch((reason: unknown) => {
          if (!signal.aborted) fail(String(reason));
        });
      return () => controller.abort();
    },
  );
  return (
    <>
      <Loading fallback={<small>Loading editor…</small>}>
        <SqlEditor value={props.value} change={props.choose} catalog={catalog()} run={props.run}>
          {props.children}
        </SqlEditor>
      </Loading>
      <Show when={error()}>
        <p role="alert">{error()}</p>
      </Show>
      <details>
        <summary>Tables & examples</summary>
        <aside class={styles.scroll}>
          <small>Timestamps and durations in ns. Metric values use the instrument’s unit.</small>
          <For each={catalog()?.tables}>
            {(table) => (
              <details>
                <summary>{table.name}</summary>
                <For each={table.columns}>
                  {(column) => (
                    <div>
                      <code>{column.name}</code> · {column.type}
                      {unit(table.name, column.name, column.type)}{" "}
                      <small>{column.description}</small>
                    </div>
                  )}
                </For>
              </details>
            )}
          </For>
          <For each={catalog()?.examples}>
            {(example) => (
              <details>
                <summary>{example.title}</summary>
                <code>{example.sql}</code>
                <Button onClick={() => props.choose(example.sql)}>Use SQL</Button>
              </details>
            )}
          </For>
        </aside>
      </details>
    </>
  );
}

export function Sample(props: { data: Rows }) {
  const cell = (i: number, value: Cell) => {
    const column = props.data.columns[i];
    return column ? cellText(column, value) : String(value);
  };
  return (
    <div class={styles.sample}>
      <table>
        <caption>
          First {Math.min(props.data.rows.length, 20)} of {props.data.rows.length} rows
          {props.data.truncated ? " · truncated" : ""}
        </caption>
        <thead>
          <tr>
            <For each={props.data.columns}>
              {(column) => (
                <th>
                  {column.name}{" "}
                  <small>{[column.type, column.unit].filter(Boolean).join(" ")}</small>
                </th>
              )}
            </For>
          </tr>
        </thead>
        <tbody>
          <For each={props.data.rows.slice(0, 20)}>
            {(row) => (
              <tr>
                <For each={row}>{(value, i) => <td>{cell(i(), value)}</td>}</For>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}

export function fields(view: View) {
  return typeof view === "string" ? {} : (view.fields ?? {});
}

/** One line on how a result column fills a role, or what the role still needs. */
export function verdict(check: Fit, columns: Column[] | undefined, mapped?: string) {
  const { role } = check;
  const column = check.column === undefined ? undefined : columns?.[check.column];
  if (!columns) return { ok: undefined, text: `Needs ${needs[role] ?? "a column"}` };
  if (check.problem === "missing")
    return {
      ok: false,
      text: mapped ? `No column named ${mapped}` : `No column fits. Return ${needs[role]}`,
    };
  if (check.problem === "ambiguous")
    return { ok: false, text: `Several columns could be ${role}. Name one here.` };
  if (check.problem === "numeric")
    return { ok: false, text: `${column?.name} is ${column?.type}; ${role} needs a number` };
  if (check.problem === "timestamp")
    return { ok: false, text: `${column?.name} is ${column?.type}; time needs a timestamp` };
  if (!column) return { ok: undefined, text: "Not in this query" };
  return { ok: true, text: `${column.name} · ${column.type}` };
}
