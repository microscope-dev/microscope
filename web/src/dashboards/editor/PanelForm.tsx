import { createEffect, createSignal, onCleanup, Show, untrack, useContext } from "solid-js";

import { Button } from "../../ui/Button";
import { Segmented } from "../../ui/Segmented";
import { ensureVisualHost, isVisualHostLoaded } from "../../visualize/host";
import type { Source } from "../Board";
import { markOf, type Panel, panelHeight, type View, withPanelHeight } from "../model";
import { plugin, validOption } from "../packages";
import { ChartPane } from "./ChartPane";
import { best, problems, sameQuery } from "./charts";
import { createPreview } from "./preview";
import { QueryPane } from "./QueryPane";
import { EditorTime } from "./time";

import styles from "./editor.module.css";

export const defaultSql = "SELECT ts, severity, body FROM logs ORDER BY ts DESC LIMIT 50";

function invalidOption(view: View) {
  if (typeof view === "string") return "";
  for (const [key, fallback] of Object.entries(plugin(view.mark)?.options ?? {}))
    if (Object.hasOwn(view, key) && !validOption(view[key], fallback))
      return `${key}: expected a ${typeof fallback === "number" ? "positive number" : typeof fallback}`;
  return "";
}

/** Record the module used for this edit, without pinning future redraws to it. */
async function withDigest(view: View): Promise<View> {
  const item = plugin(markOf(view));
  if (!item || item.kind !== "custom" || typeof view === "string") return view;
  const bytes = new Uint8Array(item.wasm);
  const hash = await crypto.subtle.digest("SHA-256", bytes);
  const hex = Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0"));
  return { ...view, digest: `sha256:${hex.join("")}` };
}

export function PanelForm(props: {
  initial: Panel;
  /** The panel is not on the dashboard yet. */
  fresh: boolean;
  source: Source;
  dirty: (changed: boolean) => void;
  apply: (panel: Panel) => void;
  cancel: () => void;
}) {
  const initial = props.initial;
  const time = useContext(EditorTime);
  const [title, setTitle] = createSignal(initial.title);
  const [profile, setProfile] = createSignal(!!initial.profile);
  const [sql, setSql] = createSignal(initial.sql ?? defaultSql);
  const [view, setView] = createSignal(initial.view);
  const [invalid, refuse] = createSignal("");
  // On a phone, the query and the chart settings take turns below the chart.
  const [pane, setPane] = createSignal<"query" | "chart">("query");
  createEffect(
    () =>
      title() !== initial.title ||
      view() !== initial.view ||
      profile() !== !!initial.profile ||
      (!profile() && sql() !== initial.sql),
    (changed) => {
      props.dirty(changed);
    },
  );
  // Until someone picks a chart, a new query gets one that can draw it.
  const fresh = untrack(() => props.fresh);
  let follow = fresh;
  void ensureVisualHost().catch(() => {});
  let disposed = false;
  let resultGen = 0;
  onCleanup(() => {
    disposed = true;
  });
  const preview = createPreview(
    () => props.source,
    profile,
    sql,
    (result) => {
      const gen = ++resultGen;
      if (!follow || result.kind !== "rows") return;
      const pick = () => {
        if (disposed || gen !== resultGen || !follow || untrack(profile)) return;
        if (problems(untrack(view), result).length > 0) setView(best(result));
      };
      if (isVisualHostLoaded()) pick();
      else void ensureVisualHost().then(pick, () => {});
    },
  );
  function type(text: string) {
    if (!sameQuery(text, untrack(sql))) preview.edited();
    setSql(text);
  }
  function use(example: string) {
    follow = true;
    setSql(example);
    void preview.run(example);
  }
  async function apply() {
    const problem = invalidOption(view());
    refuse(problem);
    if (problem) {
      setPane("chart");
      return;
    }
    const chosen = withPanelHeight(await withDigest(view()), panelHeight(initial.view));
    const base = { id: initial.id, title: title(), width: initial.width, view: chosen };
    props.apply(profile() ? { ...base, profile: "cpu" } : { ...base, sql: sql() });
  }
  return (
    <div class={styles.form} data-pane={profile() ? "chart" : pane()}>
      <div class={styles.head}>
        <input
          aria-label="Panel title"
          placeholder="Panel title"
          value={title()}
          onFocus={(event) => {
            if (fresh && title() === initial.title) event.currentTarget.select();
          }}
          onInput={(event) => setTitle(event.currentTarget.value)}
        />
        <div class={styles.reads}>
          <Segmented
            label="Data"
            value={profile() ? "cpu" : "sql"}
            options={[
              { value: "sql", label: "SQL" },
              { value: "cpu", label: "CPU profile" },
            ]}
            onChange={(kind) => {
              if ((kind === "cpu") === profile()) return;
              const cpu = kind === "cpu";
              setProfile(cpu);
              setView(cpu === !!initial.profile ? initial.view : cpu ? "flame" : "table");
              follow = true;
            }}
          />
          {time?.()}
        </div>
        <div class={styles.ends}>
          <Button onClick={props.cancel}>Cancel</Button>
          <Button variant="primary" onClick={apply}>
            Apply
          </Button>
        </div>
      </div>
      <Show when={!profile()}>
        <Segmented
          class={styles.switch}
          label="Editing"
          value={pane()}
          options={[
            { value: "query", label: "Query" },
            { value: "chart", label: "Chart" },
          ]}
          onChange={setPane}
        />
        <QueryPane source={props.source} sql={sql()} change={type} use={use} preview={preview} />
      </Show>
      <ChartPane
        source={props.source}
        view={view()}
        profile={profile()}
        change={(next) => {
          follow = false;
          refuse("");
          setView(next);
        }}
        use={use}
        invalid={invalid()}
        preview={preview}
      />
    </div>
  );
}
