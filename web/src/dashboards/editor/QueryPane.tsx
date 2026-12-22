import {
  createEffect,
  createMemo,
  createSignal,
  lazy,
  Loading,
  Match,
  Show,
  Switch,
} from "solid-js";

import { getJson } from "../../api";
import { Button } from "../../ui/Button";
import { Menu } from "../../ui/Menu";
import { Tabs } from "../../ui/Tabs";
import type { Source } from "../Board";
import { type Catalog, readCatalog, sqlCatalog } from "../validate";
import type { Preview } from "./preview";
import { Sample } from "./Sample";
import { Examples, Tables } from "./Schema";
import type { SqlControl } from "./SqlEditor";

import styles from "./editor.module.css";

const SqlEditor = lazy(() => import("./SqlEditor"), { export: "SqlEditor" });

const apple = /Mac|iPhone|iPad/u.test(navigator.userAgent);

/** The query, with its results and what it can read below it. */
export function QueryPane(props: {
  source: Source;
  sql: string;
  change: (sql: string) => void;
  /** Replaces the query with an example and runs it. */
  use: (sql: string) => void;
  preview: Preview;
}) {
  const [catalog, setCatalog] = createSignal<Catalog | null>(null);
  const [error, fail] = createSignal("");
  const [chosen, choose] = createSignal("results");
  let editor: SqlControl | undefined;
  async function load(run: boolean, signal: AbortSignal) {
    try {
      const schema = await (run ? getJson("/api/run/schema", { signal }) : sqlCatalog());
      if (!signal.aborted) setCatalog(readCatalog(schema));
    } catch (reason) {
      if (!signal.aborted) fail(String(reason));
    }
  }
  const local = createMemo(() => props.source.kind === "run");
  createEffect(local, (run) => {
    setCatalog(null);
    fail("");
    const controller = new AbortController();
    const { signal } = controller;
    void load(run, signal);
    return () => controller.abort();
  });
  const run = () => {
    if (!props.preview.busy()) void props.preview.run();
  };
  const tabs = () => [
    { id: "results", label: "Results" },
    { id: "tables", label: "Tables" },
    { id: "examples", label: "Examples" },
    ...(props.preview.plan() ? [{ id: "plan", label: "Plan" }] : []),
  ];
  const tab = () => (chosen() === "plan" && !props.preview.plan() ? "results" : chosen());
  const rows = () => {
    const result = props.preview.result();
    return result?.kind === "rows" ? result : undefined;
  };
  return (
    <section class={styles.query} aria-label="Query">
      <div class={styles.sql}>
        <Loading fallback={<small>Loading editor…</small>}>
          <SqlEditor
            value={props.sql}
            change={props.change}
            catalog={catalog()}
            run={run}
            control={(control) => {
              editor = control;
            }}
          />
        </Loading>
      </div>
      <div class={styles.bar}>
        <span role="status">{props.preview.busy() ? "Reading…" : props.preview.status()}</span>
        <Button variant="ghost" onClick={() => editor?.format()}>
          Format
        </Button>
        <Menu
          label="⋯"
          ariaLabel="More"
          placement="bottom-end"
          items={[
            {
              kind: "item",
              id: "explain",
              label: "Explain",
              run: () => {
                choose("plan");
                void props.preview.explain();
              },
            },
            {
              kind: "item",
              id: "copy",
              label: "Copy CLI command",
              disabled: props.source.scope.machine !== undefined,
              run: () => void props.preview.copy(),
            },
          ]}
        />
        <Show
          when={!props.preview.busy()}
          fallback={<Button onClick={props.preview.stop}>Stop</Button>}
        >
          <Button
            variant={props.preview.stale() || !props.preview.result() ? "primary" : "default"}
            aria-keyshortcuts="Control+Enter Meta+Enter"
            onClick={run}
          >
            Run
            <kbd aria-hidden="true">{apple ? "⌘↵" : "Ctrl ↵"}</kbd>
          </Button>
        </Show>
      </div>
      <Show when={props.preview.error()}>
        <p class={styles.error} role="alert">
          {props.preview.error()}
        </p>
      </Show>
      <Tabs label="Query details" fill tabs={tabs()} selected={tab()} onSelect={choose}>
        <Switch>
          <Match when={tab() === "results"}>
            <Show when={rows()}>
              {(data) => (
                <div class={styles.results} data-stale={props.preview.stale() ? "" : undefined}>
                  <Sample data={data()} limit={100} />
                </div>
              )}
            </Show>
          </Match>
          <Match when={tab() === "plan"}>
            <pre>{props.preview.plan()}</pre>
          </Match>
          <Match when={error()}>
            <p class={styles.error} role="alert">
              {error()}
            </p>
          </Match>
          <Match when={tab() === "tables" ? catalog() : null}>
            {(schema) => (
              <Tables
                tables={schema().tables}
                current={/\bfrom\s+(\w+)/iu.exec(props.sql)?.[1]?.toLowerCase()}
                insert={(name) => editor?.insert(name)}
              />
            )}
          </Match>
          <Match when={tab() === "examples" ? catalog() : null}>
            {(schema) => <Examples examples={schema().examples} use={props.use} />}
          </Match>
        </Switch>
      </Tabs>
    </section>
  );
}
