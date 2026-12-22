import { For } from "solid-js";

import type { Cell, Rows } from "../model";
import { cellText } from "../Visualization";

import styles from "./Sample.module.css";

const numeric = /^(int|float|duration)$/u;

/** Result rows as text, the first `limit` of them. */
export function Sample(props: { data: Rows; limit?: number }) {
  const cell = (i: number, value: Cell) => {
    const column = props.data.columns[i];
    return column ? cellText(column, value) : String(value);
  };
  const right = (i: number) => (numeric.test(props.data.columns[i]?.type ?? "") ? "" : undefined);
  const cut = () => props.limit !== undefined && props.data.rows.length > props.limit;
  return (
    <table class={styles.sample}>
      <caption class={props.limit !== undefined && !cut() ? "visually-hidden" : undefined}>
        {cut() ? `First ${props.limit} of ` : ""}
        {props.data.rows.length} rows
        {props.data.truncated ? " · truncated" : ""}
      </caption>
      <thead>
        <tr>
          <For each={props.data.columns}>
            {(column, i) => (
              <th data-number={right(i())}>
                {column.name} <small>{[column.type, column.unit].filter(Boolean).join(" ")}</small>
              </th>
            )}
          </For>
        </tr>
      </thead>
      <tbody>
        <For each={props.data.rows.slice(0, props.limit)}>
          {(row) => (
            <tr>
              <For each={row}>
                {(value, i) => <td data-number={right(i())}>{cell(i(), value)}</td>}
              </For>
            </tr>
          )}
        </For>
      </tbody>
    </table>
  );
}
