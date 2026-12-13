import type { JSX } from "@solidjs/web";
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  lazy,
  Loading,
  onCleanup,
  Show,
  untrack,
} from "solid-js";

import { ApiError, getJson, isRecord } from "../../api";
import { Button } from "../../ui/Button";
import { uniqueId } from "../../ui/focus";
import { Sandbox } from "../../visualize/sandbox";
import type { Source } from "../Board";
import {
  type Cell,
  type Column,
  markOf,
  type Panel,
  type Result,
  type Rows,
  type View,
} from "../model";
import { marks, plugin, type Option, validOption } from "../packages";
import { type Fit, fit, project, type Projection, roles } from "../packages/project";
import { createProfiles } from "../profiles";
import { sqlReader, sqlRequest } from "../sql";
import { sqlCatalog } from "../validate";
import { cellText, Visualization } from "../Visualization";
import { command } from "./draft";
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

const label = (id: string) => (id.includes("/") ? id : `${id[0]?.toUpperCase()}${id.slice(1)}`);

function Icon(props: { projection: Projection | undefined }) {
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

function Query(props: {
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

function Sample(props: { data: Rows }) {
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

function fields(view: View) {
  return typeof view === "string" ? {} : (view.fields ?? {});
}

/** One line on how a result column fills a role, or what the role still needs. */
function verdict(check: Fit, columns: Column[] | undefined, mapped?: string) {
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
  const [invalid, refuse] = createSignal("");
  const [status, notify] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const sandbox = new Sandbox("/visualizer-frame");
  const profiles = createProfiles();
  const chart = uniqueId("chart");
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
  // Preview the saved query on open; afterwards any change clears results that no longer match.
  let opened = false;
  createEffect(
    () => [props.source, sql(), profile()] as const,
    ([source, , cpu]) => {
      if (opened) return reset();
      opened = true;
      if (cpu ? !source.active : source.kind !== "capture") untrack(() => void run("preview"));
    },
  );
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
    const started = performance.now();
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
          if (signal.aborted) return;
          show(rows);
          notify(`${rows.rows.length} rows in ${Math.round(performance.now() - started)} ms`);
        } finally {
          reader.dispose();
        }
      }
    } catch (reason) {
      if (!signal.aborted)
        fail(reason instanceof ApiError ? (reason.detail ?? reason.message) : String(reason));
    } finally {
      if (!signal.aborted) setBusy(false);
    }
  }
  function preview() {
    if (!busy()) void run("preview");
  }
  const selected = createMemo(() => plugin(mark()));
  const projection = () => selected()?.projection;
  const guide = () => {
    const p = projection();
    return p ? guides[p] : undefined;
  };
  // The editor lays out long queries over several lines, so compare words.
  const usingExample = () =>
    guide()?.sql?.split(/\s+/u).join(" ") === sql().split(/\s+/u).join(" ");
  const options = createMemo(() => Object.entries(selected()?.options ?? {}));
  const choices = createMemo(() =>
    marks().filter((id) => {
      const item = plugin(id);
      return item && (roles[item.projection] === null) === profile();
    }),
  );
  const rows = () => {
    const result = data();
    return result?.kind === "rows" ? result : undefined;
  };
  const compatible = createMemo(() => {
    const result = rows();
    if (!result) return [];
    return choices().filter((id) => {
      try {
        const item = plugin(id);
        if (!item) return false;
        // Two rows are enough to catch a single-row chart like stat without drawing everything.
        project(item.projection, {}, { ...result, rows: result.rows.slice(0, 2) }, 400, 0, 200);
        return true;
      } catch {
        return false;
      }
    });
  });
  const checks = createMemo(() => {
    const p = projection();
    const result = rows();
    return p && result ? fit(p, fields(view()), result.columns) : undefined;
  });
  const broken = () => checks()?.some((check) => check.problem) ?? false;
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
    refuse("");
    const current = view();
    for (const [key, fallback] of options()) {
      if (typeof current === "string" || !Object.hasOwn(current, key)) continue;
      if (!validOption(current[key], fallback)) {
        refuse(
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
  const actions = (
    <>
      <Show when={!busy()} fallback={<Button onClick={stop}>Stop</Button>}>
        <Show when={!profile()}>
          <Button variant="ghost" onClick={() => run("explain")}>
            Explain
          </Button>
          <Button
            variant="ghost"
            disabled={props.source.scope.machine !== undefined}
            onClick={() => run("copy")}
          >
            Copy CLI
          </Button>
        </Show>
        <Button variant="primary" onClick={preview}>
          Run
        </Button>
      </Show>
    </>
  );
  return (
    <div class={styles.form}>
      <div class={styles.head}>
        <label class={styles.grow}>
          Panel title <input value={title()} onInput={(e) => setTitle(e.currentTarget.value)} />
        </label>
        <label>
          Width
          <input
            type="number"
            min="1"
            max="12"
            value={width()}
            onInput={(e) => resize(e.currentTarget.valueAsNumber)}
          />
        </label>
        <label>
          Query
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
      <div class={styles.panes}>
        <section class={styles.pane} aria-label="Query and results">
          <Show
            when={!profile()}
            fallback={
              <div class={styles.sql}>
                <div class={styles.bar}>
                  <strong>CPU profile</strong>
                  <small class={styles.grow}>
                    Sampled CPU by time overlap, not request attribution.
                  </small>
                  {actions}
                </div>
              </div>
            }
          >
            <Query source={props.source} value={sql()} choose={setSql} run={preview}>
              {actions}
            </Query>
          </Show>
          <small role="status">{busy() ? "Reading…" : status()}</small>
          <Show when={error()}>
            <p role="alert">{error()}</p>
          </Show>
          <Show when={plan()}>
            <pre class={styles.plan}>{plan()}</pre>
          </Show>
          <Show when={rows()}>{(result) => <Sample data={result()} />}</Show>
        </section>
        <section class={styles.side} aria-label="Preview and chart">
          <div class={styles.preview}>
            <strong>{title() || "Untitled panel"}</strong>
            <Show
              when={data()}
              keyed
              fallback={
                <p class={styles.empty}>
                  {busy()
                    ? "Reading…"
                    : error()
                      ? "Fix the query error to preview the chart."
                      : "Run the query to preview the chart."}
                </p>
              }
            >
              {(result) => (
                <Show
                  when={!broken()}
                  fallback={
                    <div class={styles.empty}>
                      <strong>{label(mark())} can’t draw this query yet</strong>
                      <For each={checks()?.filter((check) => check.problem)}>
                        {(check) => (
                          <small class={styles.bad}>
                            {check.role}:{" "}
                            {
                              verdict(
                                check,
                                result.kind === "rows" ? result.columns : undefined,
                                fields(view())[check.role],
                              ).text
                            }
                          </small>
                        )}
                      </For>
                      <div class={styles.bar}>
                        <Show when={!profile() && guide()?.sql}>
                          {(example) => (
                            <Button variant="primary" onClick={() => setSql(example())}>
                              Use example query
                            </Button>
                          )}
                        </Show>
                        <For each={compatible()}>
                          {(id) => <Button onClick={() => select(id)}>Show as {label(id)}</Button>}
                        </For>
                      </div>
                    </div>
                  }
                >
                  <Visualization data={result} sandbox={sandbox} view={view()} select={() => {}} />
                  <Show when={result.kind === "tree"}>
                    <small>{result.kind === "tree" ? result.frames.length : 0} frames</small>
                  </Show>
                </Show>
              )}
            </Show>
          </div>
          <fieldset class={styles.charts}>
            <legend>Chart</legend>
            <Show when={!choices().includes(mark())}>
              <label class={styles.chart}>
                <input class="visually-hidden" type="radio" name={chart} checked />
                <Icon projection={projection()} />
                <span>{mark()} (saved)</span>
              </label>
            </Show>
            <For each={choices()}>
              {(id) => {
                const kind = () => plugin(id)?.projection;
                return (
                  <label
                    class={styles.chart}
                    title={(() => {
                      const p = kind();
                      return p ? guides[p].about : undefined;
                    })()}
                  >
                    <input
                      class="visually-hidden"
                      type="radio"
                      name={chart}
                      checked={mark() === id}
                      onChange={() => select(id)}
                    />
                    <Icon projection={kind()} />
                    <span>{label(id)}</span>
                    <Show when={compatible().includes(id)}>
                      <small class={styles.fits}>fits</small>
                    </Show>
                  </label>
                );
              }}
            </For>
          </fieldset>
          <p class={styles.about}>
            {guide()?.about}{" "}
            <Show when={!broken() && !profile() && guide()?.sql !== undefined && !usingExample()}>
              <Button onClick={() => setSql(guide()?.sql ?? sql())}>Use example query</Button>
            </Show>
          </p>
          <Show when={(roles[projection() ?? "table"] ?? []).length > 0}>
            <div class={styles.columns} role="group" aria-label="Columns">
              <strong>Columns</strong>
              <For each={roles[projection() ?? "table"]}>
                {(spec, index) => {
                  const name = spec.replace(/\?$/u, "");
                  const list = uniqueId("columns");
                  const mapped = () => fields(view())[name];
                  const result = () =>
                    verdict(
                      checks()?.[index()] ?? { role: name, optional: spec !== name },
                      rows()?.columns,
                      mapped(),
                    );
                  return (
                    <div class={styles.check}>
                      <label>
                        {name}
                        <input
                          list={list}
                          placeholder="Auto"
                          value={mapped() ?? ""}
                          onInput={(e) => mapField(name, e.currentTarget.value)}
                        />
                      </label>
                      <datalist id={list}>
                        <For each={rows()?.columns}>
                          {(column) => <option value={column.name}>{column.type}</option>}
                        </For>
                      </datalist>
                      <small
                        class={[
                          result().ok === true && styles.ok,
                          result().ok === false && styles.bad,
                        ]}
                      >
                        {result().ok === true ? "✓ " : result().ok === false ? "✗ " : ""}
                        {result().text}
                        {spec === name ? "" : " · optional"}
                      </small>
                    </div>
                  );
                }}
              </For>
            </div>
          </Show>
          <Show when={options().length > 0}>
            <div class={styles.columns} role="group" aria-label="Options">
              <strong>Options</strong>
              <For each={options()}>
                {([key, fallback]) => {
                  const value = () => {
                    const current = view();
                    return typeof current === "string" ? fallback : (current[key] ?? fallback);
                  };
                  return (
                    <div class={styles.check}>
                      <label>
                        {key}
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
                    </div>
                  );
                }}
              </For>
            </div>
          </Show>
        </section>
      </div>
      <div class={styles.foot}>
        <small class={styles.grow}>Ctrl/⌘+Enter runs · Esc closes</small>
        <Show when={invalid()}>
          <span role="alert">{invalid()}</span>
        </Show>
        <Button onClick={props.cancel}>Cancel</Button>
        <Button variant="primary" onClick={apply}>
          Apply
        </Button>
      </div>
    </div>
  );
}
