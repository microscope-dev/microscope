import { createMemo, createSignal, For, Show } from "solid-js";

import { aria } from "../../ui/focus";
import type { Catalog } from "../validate";

import styles from "./Schema.module.css";

type Table = Catalog["tables"][number];
type Column = Table["columns"][number];

function unit(table: string, { name, type }: Column) {
  if (type === "timestamp" || type === "duration") return " (ns)";
  if (name === "value" && (table === "metrics" || table === "histograms"))
    return " (see unit column)";
  return "";
}

/** The columns most tables share, such as the service and host a row came from. */
export function origins(tables: readonly Table[]): Set<string> {
  const counts = new Map<string, number>();
  for (const { columns } of tables)
    for (const { name, description } of columns) {
      const key = `${name}\n${description}`;
      counts.set(key, (counts.get(key) ?? 0) + 1);
    }
  const shared = [...counts].filter(([, n]) => n > 2 && n > tables.length / 2);
  return new Set(shared.map(([key]) => key.split("\n")[0] ?? ""));
}

/** Every table and its columns. Choosing a column puts it in the query. */
export function Tables(props: {
  tables: Catalog["tables"];
  /** The table the query reads, which shows first. */
  current: string | undefined;
  insert: (name: string) => void;
}) {
  const [picked, pick] = createSignal<string>();
  const [text, setText] = createSignal("");
  const shared = createMemo(() => origins(props.tables));
  const named = (name: string | undefined) => props.tables.find((each) => each.name === name);
  const table = () => named(picked()) ?? named(props.current) ?? props.tables[0];
  const matches = (each: Table | undefined) => {
    const wanted = text().trim().toLowerCase();
    return (each?.columns ?? []).filter(({ name, description }) =>
      `${name} ${description}`.toLowerCase().includes(wanted),
    );
  };
  const found = createMemo(() => matches(table()));
  const own = () => found().filter(({ name }) => !shared().has(name));
  const common = () => found().filter(({ name }) => shared().has(name));
  const list = (columns: () => Column[]) => (
    <For each={columns()}>
      {(column) => (
        <button type="button" class={styles.column} onClick={() => props.insert(column.name)}>
          <code>{column.name}</code>
          <code>
            {column.type}
            {unit(table()?.name ?? "", column)}
          </code>
          <span>{column.description}</span>
        </button>
      )}
    </For>
  );
  return (
    <div class={styles.tables}>
      <nav aria-label="Tables">
        <For each={props.tables}>
          {(each) => (
            <button
              type="button"
              aria-current={aria(each === table())}
              onClick={() => pick(each.name)}
            >
              {each.name}
              <Show when={text().trim()}>
                <small>{matches(each).length}</small>
              </Show>
            </button>
          )}
        </For>
      </nav>
      <div class={styles.columns}>
        <input
          type="search"
          aria-label="Find a column"
          placeholder="Find a column"
          value={text()}
          onInput={(event) => setText(event.currentTarget.value)}
        />
        {list(own)}
        <Show when={common().length > 0}>
          <h3>Where it came from</h3>
          {list(common)}
        </Show>
      </div>
    </div>
  );
}

export function Examples(props: { examples: Catalog["examples"]; use: (sql: string) => void }) {
  return (
    <div class={styles.examples}>
      <For each={props.examples}>
        {(example) => (
          <button type="button" onClick={() => props.use(example.sql)}>
            {example.title}
            <code>{example.sql}</code>
          </button>
        )}
      </For>
    </div>
  );
}
