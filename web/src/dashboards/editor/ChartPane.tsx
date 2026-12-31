import { createMemo, createSignal, For, onCleanup, onSettled, Show } from "solid-js";

import { Button } from "../../ui/Button";
import { aria, uniqueId } from "../../ui/focus";
import { ensureVisualHost, isVisualHostLoaded, visualHostReady } from "../../visualize/host";
import { Sandbox } from "../../visualize/sandbox";
import type { Source } from "../Board";
import { defaultPanelHeight, markOf, type View } from "../model";
import { fit, type Option, plugin, type Projection } from "../packages";
import { Visualization } from "../Visualization";
import { chartsFor, explain, fields, label, mapField, problems, withMark } from "./charts";
import { guides } from "./guide";
import type { Preview } from "./preview";

import styles from "./editor.module.css";

// Below the chart: its caption, and the gap above it.
const CAPTION = 28;

function Icon(props: { projection: Projection | undefined }) {
  return (
    <svg
      viewBox="0 0 16 16"
      width="20"
      height="20"
      fill="none"
      stroke="currentColor"
      stroke-width="1.4"
      aria-hidden="true"
    >
      <path d={props.projection ? guides[props.projection].icon : "M3 8h10"} />
    </svg>
  );
}

function Chart(props: {
  source: Source;
  view: View;
  profile: boolean;
  use: (sql: string) => void;
  preview: Preview;
}) {
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());
  const [height, resize] = createSignal(defaultPanelHeight);
  let box: HTMLDivElement | undefined;
  onSettled(() => {
    const element = box;
    if (!element) return;
    const observer = new ResizeObserver(() => resize(element.clientHeight - CAPTION));
    observer.observe(element);
    return () => observer.disconnect();
  });
  const wrong = createMemo(() => {
    visualHostReady();
    const result = props.preview.result();
    return result?.kind === "rows" ? problems(props.view, result) : [];
  });
  const example = () => {
    const projection = plugin(markOf(props.view))?.projection;
    return projection && guides[projection].sql;
  };
  // The query pane shows its own errors.
  const failed = () => {
    const error = props.preview.error();
    return error && !props.profile ? "The query failed" : error;
  };
  const nothing = () => {
    const result = props.preview.result();
    if (result?.kind !== "rows" || result.rows.length > 0) return "";
    const { service, environment } = props.source.scope;
    const from = [service, environment].filter(Boolean).join(", ");
    return `No rows${from ? ` for ${from}` : ""} in this time range`;
  };
  return (
    <div class={styles.preview} data-stale={props.preview.stale() ? "" : undefined}>
      <div
        ref={(element) => {
          box = element;
        }}
      >
        <Show
          when={props.preview.result()}
          fallback={
            <div class={styles.empty}>
              <p>{props.preview.busy() ? "Reading…" : failed()}</p>
            </div>
          }
        >
          {(result) => (
            <Show
              when={wrong().length === 0 && !nothing()}
              fallback={
                <div class={styles.empty}>
                  <For each={wrong().length > 0 ? wrong() : [nothing()]}>
                    {(text) => <p>{text}</p>}
                  </For>
                  <Show when={wrong().length > 0 && example()}>
                    {(sql) => (
                      <Button onClick={() => props.use(sql())}>Use an example query</Button>
                    )}
                  </Show>
                </div>
              }
            >
              <Visualization
                data={result()}
                sandbox={sandbox}
                view={props.view}
                viewportHeight={height()}
                select={() => {}}
              />
            </Show>
          )}
        </Show>
      </div>
    </div>
  );
}

function Types(props: {
  view: View;
  profile: boolean;
  pick: (id: string) => void;
  preview: Preview;
}) {
  const name = uniqueId("chart");
  const mark = () => markOf(props.view);
  const ids = createMemo(() => {
    const known = chartsFor(props.profile);
    return known.includes(mark()) ? known : [mark(), ...known];
  });
  const misfits = createMemo(() => {
    visualHostReady();
    const result = props.preview.result();
    const found = new Map<string, string>();
    if (result?.kind !== "rows") return found;
    for (const id of ids()) {
      const [first] = problems(id === mark() ? props.view : id, result);
      if (first) found.set(id, first);
    }
    return found;
  });
  return (
    <fieldset class={styles.types}>
      <legend class="visually-hidden">Chart</legend>
      <For each={ids()}>
        {(id) => {
          const item = () => plugin(id);
          const projection = () => item()?.projection;
          const about = () => {
            const found = item();
            if (!found) return "This visualizer is missing";
            if (found.kind === "custom") return `Custom WebAssembly visualizer (${found.file})`;
            return misfits().get(id) ?? guides[found.projection].about;
          };
          return (
            <label
              title={about()}
              data-custom={item()?.kind === "custom" ? "" : undefined}
              data-misfit={misfits().has(id) ? "" : undefined}
            >
              <input
                class="visually-hidden"
                type="radio"
                name={name}
                checked={mark() === id}
                onChange={() => props.pick(id)}
              />
              <Icon projection={projection()} />
              <span>{label(id)}</span>
            </label>
          );
        }}
      </For>
    </fieldset>
  );
}

function Columns(props: { view: View; change: (view: View) => void; preview: Preview }) {
  const columns = () => {
    const result = props.preview.result();
    return result?.kind === "rows" ? result.columns : undefined;
  };
  const checks = createMemo(() => {
    visualHostReady();
    const projection = plugin(markOf(props.view))?.projection;
    const found = columns();
    return projection && found && isVisualHostLoaded()
      ? fit(projection, fields(props.view), found)
      : [];
  });
  const names = () => columns()?.map(({ name }) => name) ?? [];
  return (
    <For each={checks().map(({ role }) => role)}>
      {(role) => {
        const id = uniqueId("column");
        const check = () => checks().find((each) => each.role === role);
        const mapped = () => fields(props.view)[role];
        const problem = () => {
          const now = check();
          return now && explain(now, columns() ?? [], mapped());
        };
        const current = () => {
          const at = check()?.column;
          return mapped() ?? (at === undefined ? "" : (columns()?.[at]?.name ?? ""));
        };
        return (
          <div>
            <label for={id}>{label(role)}</label>
            <select
              id={id}
              aria-invalid={aria(problem() !== undefined)}
              title={problem()}
              onChange={(event) =>
                props.change(mapField(props.view, role, event.currentTarget.value, columns() ?? []))
              }
            >
              <Show when={!current() || mapped()}>
                <option value="" selected={!current()}>
                  {check()?.optional ? "None" : mapped() ? "Automatic" : "Choose"}
                </option>
              </Show>
              <Show when={current() && !names().includes(current())}>
                <option selected>{current()}</option>
              </Show>
              <For each={names()}>
                {(name) => <option selected={name === current()}>{name}</option>}
              </For>
            </select>
          </div>
        );
      }}
    </For>
  );
}

function Options(props: { view: View; change: (view: View) => void }) {
  const options = createMemo(() => Object.entries(plugin(markOf(props.view))?.options ?? {}));
  const configure = (key: string, value: Option) =>
    props.change({
      ...(typeof props.view === "string" ? { mark: props.view } : props.view),
      [key]: value,
    });
  return (
    <For each={options()}>
      {([key, fallback]) => {
        const id = uniqueId("option");
        const value = () =>
          typeof props.view === "string" ? fallback : (props.view[key] ?? fallback);
        const name = () => {
          const projection = plugin(markOf(props.view))?.projection;
          return (projection && guides[projection].options?.[key]) ?? key;
        };
        return (
          <div>
            <label for={id}>{name()}</label>
            {typeof fallback === "boolean" ? (
              <input
                id={id}
                type="checkbox"
                checked={value() === true}
                onChange={(event) => configure(key, event.currentTarget.checked)}
              />
            ) : typeof fallback === "number" ? (
              <input
                id={id}
                type="number"
                step="any"
                value={String(value())}
                onInput={(event) => configure(key, event.currentTarget.valueAsNumber)}
              />
            ) : (
              <input
                id={id}
                value={String(value())}
                onInput={(event) => configure(key, event.currentTarget.value)}
              />
            )}
          </div>
        );
      }}
    </For>
  );
}

/** The chart, which stays in view, and its settings, which scroll below it. */
export function ChartPane(props: {
  source: Source;
  view: View;
  profile: boolean;
  change: (view: View) => void;
  use: (sql: string) => void;
  /** Why the settings cannot be applied. */
  invalid: string;
  preview: Preview;
}) {
  void ensureVisualHost();
  return (
    <section class={styles.chart} aria-label="Chart">
      <Chart
        source={props.source}
        view={props.view}
        profile={props.profile}
        use={props.use}
        preview={props.preview}
      />
      <div class={styles.settings}>
        <Types
          view={props.view}
          profile={props.profile}
          pick={(id) => props.change(withMark(props.view, id))}
          preview={props.preview}
        />
        <Show when={props.invalid}>
          <p class={styles.error} role="alert">
            {props.invalid}
          </p>
        </Show>
        <div class={styles.fields}>
          <Columns view={props.view} change={props.change} preview={props.preview} />
          <Options view={props.view} change={props.change} />
        </div>
      </div>
    </section>
  );
}
