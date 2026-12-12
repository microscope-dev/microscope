import {
  createEffect,
  createMemo,
  createSignal,
  For,
  lazy,
  Loading,
  onCleanup,
  Show,
} from "solid-js";

import { getJson, isRecord } from "../../api";
import { Button } from "../../ui/Button";
import { Sandbox } from "../../visualize/sandbox";
import type { Source } from "../Board";
import { markOf, type Panel, type View, type Result, type Rows } from "../model";
import { marks, plugin, type Option, validOption } from "../packages";
import { roles, project } from "../packages/project";
import { createProfiles } from "../profiles";
import { sqlReader, sqlRequest } from "../sql";
import { sqlCatalog } from "../validate";
import { Visualization } from "../Visualization";
import { command } from "./draft";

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

function Query(props: {
  source: Source;
  value: string;
  choose: (sql: string) => void;
  run: () => void;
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
        <SqlEditor value={props.value} change={props.choose} catalog={catalog()} run={props.run} />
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

function Sample(props: { data: Rows }) {
  return (
    <div class={styles.scroll}>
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
                  {column.name} · {column.type} {column.unit}
                </th>
              )}
            </For>
          </tr>
        </thead>
        <tbody>
          <For each={props.data.rows.slice(0, 20)}>
            {(row) => (
              <tr>
                <For each={row}>{(value) => <td>{String(value)}</td>}</For>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}

function fields(view: View) {
  return typeof view === "string" ? {} : (view.fields ?? {});
}

export function PanelForm(props: {
  initial: Panel;
  source: Source;
  dirty: (changed: boolean) => void;
  apply: (panel: Panel) => void;
  cancel: () => void;
}) {
  const initial = props.initial;
  const [title, setTitle] = createSignal(initial.title);
  const [width, resize] = createSignal(initial.width);
  const [profile, setProfile] = createSignal(!!initial.profile);
  const [sql, setSql] = createSignal(initial.sql ?? defaultSql);
  const [view, setView] = createSignal(initial.view);
  createEffect(
    () =>
      title() !== initial.title ||
      width() !== initial.width ||
      view() !== initial.view ||
      profile() !== !!initial.profile ||
      (!profile() && sql() !== initial.sql),
    (changed) => {
      props.dirty(changed);
    },
  );
  const mark = () => markOf(view());
  const [data, show] = createSignal<Result | null>(null);
  const [plan, explain] = createSignal("");
  const [error, fail] = createSignal("");
  const [status, notify] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const sandbox = new Sandbox("/visualizer-frame");
  const profiles = createProfiles();
  let active: AbortController | undefined;
  function stop() {
    active?.abort();
    profiles.dispose();
    setBusy(false);
  }
  function reset() {
    stop();
    show(null);
    explain("");
    fail("");
    notify("");
  }
  createEffect(() => [props.source, sql(), profile()], reset);
  onCleanup(() => {
    active?.abort();
    profiles.dispose();
    sandbox.dispose();
  });
  async function run(action: "preview" | "explain" | "copy") {
    reset();
    active = new AbortController();
    const { signal } = active;
    const source = props.source;
    const local = source.kind === "run";
    const query = sql();
    setBusy(true);
    try {
      if (profile()) {
        if (source.server) profiles.openServer(source.server);
        else if (source.inputs.length === 0 && source.kind !== "cloud")
          throw new Error("No CPU capture for this run");
        else await profiles.open(source.inputs);
        const result = await profiles.read(source.scope, signal);
        if (!signal.aborted) show(result);
      } else if (source.kind === "capture")
        throw new Error("SQL requires a telemetry run or hosted project.");
      else if (action === "copy") {
        const meta = local ? await getJson("/api/run", { signal }) : null;
        const id = isRecord(meta) && typeof meta.run_id === "string" ? meta.run_id : undefined;
        signal.throwIfAborted();
        await navigator.clipboard.writeText(command(query, source, id));
        if (!signal.aborted) notify(local && !id ? "Copied for latest run" : "Copied CLI command");
      } else if (action === "explain") {
        const text = await sqlRequest(local, source.scope, query, signal, true);
        if (!signal.aborted) explain(text);
      } else {
        const reader = sqlReader();
        signal.addEventListener("abort", reader.dispose, { once: true });
        try {
          const rows = await reader.read(local, source.scope, query, signal);
          if (!signal.aborted) show(rows);
        } finally {
          reader.dispose();
        }
      }
    } catch (reason) {
      if (!signal.aborted) fail(String(reason));
    } finally {
      if (!signal.aborted) setBusy(false);
    }
  }
  const selected = createMemo(() => plugin(mark()));
  const options = createMemo(() => Object.entries(selected()?.options ?? {}));
  const choices = createMemo(() =>
    marks().filter((id) => {
      const item = plugin(id);
      return item && (roles[item.projection] === null) === profile();
    }),
  );
  const compatible = createMemo(() => {
    const rows = data();
    if (rows?.kind !== "rows") return [];
    return choices().filter((id) => {
      try {
        const item = plugin(id);
        if (!item) return false;
        project(item.projection, {}, { ...rows, rows: [] }, 400, 0, 200);
        return true;
      } catch {
        return false;
      }
    });
  });
  function select(id: string) {
    const item = plugin(id);
    if (!item) return;
    const allowed = roles[item.projection] ?? [];
    const mappings = Object.entries(fields(view())).filter(
      ([name]) => allowed.includes(name) || allowed.includes(`${name}?`),
    );
    setView(
      mappings.length > 0
        ? { mark: id, fields: Object.fromEntries(mappings) }
        : id.includes("/")
          ? { mark: id }
          : id,
    );
  }
  function configure(key: string, value: Option) {
    const current = view();
    setView({ ...(typeof current === "string" ? { mark: current } : current), [key]: value });
  }
  function mapField(name: string, value: string) {
    const current = view();
    const next = { ...fields(current) };
    if (value) next[name] = value;
    else delete next[name];
    setView({ ...(typeof current === "string" ? { mark: current } : current), fields: next });
  }
  async function apply() {
    const current = view();
    for (const [key, fallback] of options()) {
      if (typeof current === "string" || !Object.hasOwn(current, key)) continue;
      if (!validOption(current[key], fallback)) {
        fail(
          `${key}: expected a ${typeof fallback === "number" ? "positive number" : typeof fallback}`,
        );
        return;
      }
    }
    const base = { id: initial.id, title: title(), width: width(), view: current };
    const item = selected();
    if (item && typeof current !== "string" && current.mark.includes("/")) {
      // Record the source used for this edit, without pinning future redraws to it.
      const bytes = new TextEncoder().encode(item.source);
      const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
      const hex = Array.from(hash, (byte) => byte.toString(16).padStart(2, "0")).join("");
      base.view = { ...current, digest: `sha256:${hex}` };
    }
    props.apply(profile() ? { ...base, profile: "cpu" } : { ...base, sql: sql() });
  }
  return (
    <>
      <div class={styles.row}>
        <label>
          Panel title <input value={title()} onInput={(e) => setTitle(e.currentTarget.value)} />
        </label>
        <label>
          Width{" "}
          <input
            type="number"
            min="1"
            max="12"
            value={width()}
            onInput={(e) => resize(e.currentTarget.valueAsNumber)}
          />
        </label>
        <label>
          Query{" "}
          <select
            value={profile() ? "cpu" : "sql"}
            onChange={(e) => {
              const cpu = e.currentTarget.value === "cpu";
              setProfile(cpu);
              setView(cpu ? "flame" : "table");
            }}
          >
            <option value="sql">SQL</option>
            <option value="cpu">CPU profile</option>
          </select>
        </label>
      </div>
      <Show
        when={!profile()}
        fallback={<small>Sampled CPU by time overlap, not request attribution.</small>}
      >
        <Query
          source={props.source}
          value={sql()}
          choose={setSql}
          run={() => {
            if (!busy()) void run("preview");
          }}
        />
      </Show>
      <Show when={error()}>
        <div role="alert">{error()}</div>
      </Show>
      <div class={styles.row}>
        <Show when={!busy()} fallback={<Button onClick={stop}>Stop</Button>}>
          <Button onClick={() => run("preview")}>Run</Button>
          <Show when={!profile()}>
            <Button onClick={() => run("explain")}>Explain</Button>
            <Button disabled={props.source.scope.machine !== undefined} onClick={() => run("copy")}>
              Copy CLI
            </Button>
          </Show>
        </Show>
        <span role="status">{busy() ? "Reading…" : status()}</span>
      </div>
      <Show when={plan()}>
        <pre class={styles.scroll}>{plan()}</pre>
      </Show>
      <div class={styles.row}>
        <label>
          View{" "}
          <select value={mark()} onChange={(e) => select(e.currentTarget.value)}>
            <Show when={!choices().includes(mark())}>
              <option value={mark()}>{mark()} (saved)</option>
            </Show>
            <For each={choices()}>{(id) => <option value={id}>{id}</option>}</For>
          </select>
        </label>
        <For each={roles[selected()?.projection ?? "table"]}>
          {(role) => {
            const name = role.replace(/\?$/u, "");
            return (
              <label>
                {role}{" "}
                <input
                  size={10}
                  placeholder="Auto"
                  value={fields(view())[name] ?? ""}
                  onInput={(e) => mapField(name, e.currentTarget.value)}
                />
              </label>
            );
          }}
        </For>
        <For each={options()}>
          {([key, fallback]) => {
            const value = () => {
              const current = view();
              return typeof current === "string" ? fallback : (current[key] ?? fallback);
            };
            return (
              <label>
                {key}{" "}
                {typeof fallback === "boolean" ? (
                  <input
                    type="checkbox"
                    checked={value() === true}
                    onChange={(e) => configure(key, e.currentTarget.checked)}
                  />
                ) : typeof fallback === "number" ? (
                  <input
                    type="number"
                    step="any"
                    value={String(value())}
                    onInput={(e) => configure(key, e.currentTarget.valueAsNumber)}
                  />
                ) : (
                  <input
                    value={String(value())}
                    onInput={(e) => configure(key, e.currentTarget.value)}
                  />
                )}
              </label>
            );
          }}
        </For>
      </div>
      <Show when={compatible().length}>
        <small>Matching views without mappings: {compatible().join(", ")}</small>
      </Show>
      <Show when={data()} keyed>
        {(result) => (
          <>
            <Visualization data={result} sandbox={sandbox} view={view()} select={() => {}} />
            {result.kind === "rows" ? (
              <Sample data={result} />
            ) : (
              <small>{result.frames.length} frames</small>
            )}
          </>
        )}
      </Show>
      <div class={styles.row}>
        <Button variant="primary" onClick={apply}>
          Apply
        </Button>
        <Button onClick={props.cancel}>Cancel</Button>
      </div>
    </>
  );
}
