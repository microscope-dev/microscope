import { type RouteDefinition, useParams } from "@solidjs/router";
import { createMemo, For, lazy, Match, onCleanup, Show, Switch } from "solid-js";

import { SignedIn } from "../../auth/SignedIn";
import { ownerFilter, sections } from "../../home/sections";
import { NotFound } from "../../pages/Placeholder";
import { useRuntime } from "../../runtime";
import { Button } from "../../ui/Button";
import { Page } from "../../ui/PageFrame";
import { Select } from "../../ui/Select";
import { EmptyState } from "../../ui/States";
import { Tabs } from "../../ui/Tabs";
import { copy, toast } from "../../ui/Toast";
import { encode, int, oneOf, text } from "../../url";
import { useQuery } from "../../useQuery";
import { Sandbox } from "../../visualize/sandbox";
import { guides } from "../editor/guide";
import { Sample } from "../editor/Sample";
import type { Result, Rows } from "../model";
import { bundled, customPlugins, plugin, type Plugin } from "../packages";
import type { Projection } from "../packages/project";
import { levelHeight } from "../packages/tree";
import { useWatcher } from "../packages/watch";
import { createTimeCursor, Visualization } from "../Visualization";
import { example } from "./examples";

import home from "../../home/home.module.css";
import styles from "./gallery.module.css";

const Source = lazy(() => import("./Source"), { export: "Source" });
const catalog = {
  latency: ["Latency budget", "Trends", "Spot minutes above your p95 latency target."],
  line: ["Line", "Trends", "Follow changes in log volume."],
  bars: ["Bars", "Trends", "Compare request counts by minute."],
  heatmap: ["Heatmap", "Distributions", "Find clusters of slow requests over time."],
  histogram: ["Histogram", "Distributions", "See how request durations are distributed."],
  flame: ["Flame graph", "CPU profiling", "Find hot paths in sampled CPU stacks."],
  functions: ["Functions", "CPU profiling", "Rank functions by time spent on CPU."],
  tree: ["Call tree", "CPU profiling", "Follow calls from parent to child."],
  differential: [
    "Differential flame graph",
    "CPU profiling",
    "See which paths gained or lost CPU time.",
  ],
  comparison: ["Function comparison", "CPU profiling", "Compare two profiles by function."],
  waterfall: ["Waterfall", "Logs and traces", "Trace a request across nested spans."],
  logs: ["Logs", "Logs and traces", "Read events in time order."],
  timeline: ["Timeline", "Logs and traces", "Find work running in parallel."],
  traces: ["Traces", "Logs and traces", "Find the slowest requests."],
  ranked: ["Ranked", "Comparisons", "Rank endpoints by p95 latency."],
  breakdown: ["Breakdown", "Comparisons", "See each endpoint’s share of traffic."],
  stat: ["Stat", "Overview", "Show a single total."],
  table: ["Table", "Overview", "Inspect exact values by endpoint."],
} satisfies Record<Projection, [string, string, string]>;

const ids = Object.keys(catalog) as Projection[];
const builtIns = ids.flatMap((id) => bundled.get(id) ?? []);
const origins = ["All visualizers", "Built-in", "Custom"];

function entry(item: Plugin) {
  if (item.kind === "custom") {
    return {
      mark: item.id,
      title: item.id,
      description: `Custom WebAssembly visualizer from ${item.file}.`,
      origin: "Custom" as const,
      category: "Custom",
      previewProjection: "table" as Projection,
    };
  }
  const [name, category, about] = catalog[item.projection];
  return {
    mark: item.projection,
    title: name,
    description: about,
    origin: "Built-in" as const,
    category,
    previewProjection: item.projection,
  };
}

const categories = ["All categories", ...new Set(ids.map((id) => catalog[id][1])), "Custom"];
const scenarios = ["Traffic spike", "Steady traffic"];
const filters = {
  ...ownerFilter,
  q: text(),
  category: oneOf(categories, "All categories"),
  origin: oneOf(origins, "All visualizers"),
  scenario: oneOf(scenarios, "Traffic spike"),
  page: int(1, 1),
};
const tabs = ["Overview", "Data", "Source"].map((label) => ({ label, id: label.toLowerCase() }));
const pageSize = 12;

function Scenario() {
  const [query, set] = useQuery(filters);
  return (
    <div class={styles.row}>
      <span class={styles.scenario}>Example data</span>
      <Select
        label="Example scenario"
        hideLabel
        value={query().scenario}
        options={scenarios.map((label) => ({ label, value: label }))}
        onChange={(scenario) => set({ scenario })}
      />
    </div>
  );
}

function Gallery() {
  const [query, set] = useQuery(filters);
  const watcher = useWatcher();
  let files: HTMLInputElement | undefined;
  const count = createMemo(() => customPlugins().size);
  function load() {
    if (!window.isSecureContext) {
      toast({ message: "Open Microscope over HTTPS or localhost to load local visualizers." });
      return;
    }
    if (watcher.selectDirectory) void watcher.selectDirectory();
    else files?.click();
  }
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());
  const matches = createMemo(() => {
    const { q, category, origin } = query();
    const term = q.trim().toLowerCase();
    return [...customPlugins().values(), ...builtIns].filter((item) => {
      const info = entry(item);
      const searchable =
        item.kind === "custom"
          ? [info.mark, item.file, info.description]
          : [info.mark, ...catalog[item.projection], guides[item.projection].about];
      return (
        (origin === "All visualizers" || origin === info.origin) &&
        (category === "All categories" || category === info.category) &&
        searchable.join(" ").toLowerCase().includes(term)
      );
    });
  });
  const page = () => Math.min(query().page, Math.ceil(matches().length / pageSize) || 1);
  const start = () => (page() - 1) * pageSize;
  const visible = createMemo(() => matches().slice(start(), start() + pageSize));
  const spike = createMemo(() => query().scenario === "Traffic spike");
  return (
    <Page
      title="Visualizers"
      badge={`${ids.length} built-in${count() ? `, ${count()} custom` : ""}`}
      actions={
        <>
          <Scenario />
          <Button variant="primary" onClick={load}>
            Load visualizers
          </Button>
          <Show when={window.isSecureContext && !watcher.selectDirectory}>
            <input
              hidden
              type="file"
              multiple
              accept=".wasm"
              ref={(el) => {
                files = el;
              }}
              onChange={(e) => {
                const input = e.currentTarget;
                if (input.files?.length) watcher.loadFiles(Array.from(input.files));
                input.value = "";
              }}
            />
          </Show>
        </>
      }
    >
      <Show when={watcher.source()} keyed>
        {(source) => (
          <div class={styles.pager}>
            <span role="status">
              {source === "repository"
                ? "Watching .microscope/views"
                : Array.isArray(source)
                  ? "Files loaded in this tab. Load again to refresh."
                  : `Watching ${source.name} in this tab`}
            </span>
            <Show when={source !== "repository"}>
              <Button onClick={watcher.stop}>
                {Array.isArray(source) ? "Unload files" : "Stop watching"}
              </Button>
            </Show>
          </div>
        )}
      </Show>
      <Show when={watcher.error()}>
        <pre class={styles.code} role="alert">
          {watcher.error()}
        </pre>
      </Show>
      <div class={home.toolbar}>
        <input
          type="search"
          aria-label="Search visualizers"
          placeholder="Search visualizers…"
          class={[home.search, styles.search]}
          value={query().q}
          onInput={(e) => set({ q: e.currentTarget.value, page: 1 }, { replace: true })}
        />
        <Select
          label="Origin"
          hideLabel
          value={query().origin}
          options={origins.map((label) => ({ label, value: label }))}
          onChange={(origin) => set({ origin, page: 1 })}
        />
        <Select
          label="Category"
          hideLabel
          value={query().category}
          options={categories.map((label) => ({ label, value: label }))}
          onChange={(category) => set({ category, page: 1 })}
        />
      </div>
      <Show
        when={visible().length}
        fallback={
          <EmptyState title="No visualizers match your filters">
            <Button
              onClick={() =>
                set({ q: "", category: "All categories", origin: "All visualizers", page: 1 })
              }
            >
              Clear filters
            </Button>
          </EmptyState>
        }
      >
        <div class={styles.grid}>
          <For each={visible()}>
            {(item) => {
              const { mark, title, description, origin, previewProjection } = entry(item);
              const data = createMemo(() => example(previewProjection, spike()));
              return (
                <a
                  class={styles.tile}
                  href={`${sections.Visualizers}/${encodeURIComponent(mark)}${encode(filters, query())}`}
                >
                  <div class={styles.thumbnail} inert aria-hidden="true">
                    <Visualization
                      sandbox={sandbox}
                      view={mark}
                      data={data()}
                      viewportHeight={
                        data().kind === "tree"
                          ? 4 * levelHeight
                          : previewProjection === "line"
                            ? 80
                            : 96
                      }
                      select={() => {}}
                    />
                  </div>
                  <strong>
                    {title}{" "}
                    <Show when={origin === "Custom"}>
                      <small class={styles.badge}>Custom</small>
                    </Show>
                  </strong>
                  <span>{description}</span>
                </a>
              );
            }}
          </For>
        </div>
        <Show when={matches().length > pageSize}>
          <div class={styles.pager}>
            <span>
              {start() + 1}–{start() + visible().length} of {matches().length}
            </span>
            <div class={styles.row}>
              <Button disabled={page() === 1} onClick={() => set({ page: page() - 1 })}>
                Previous
              </Button>
              <Button
                disabled={start() + pageSize >= matches().length}
                onClick={() => set({ page: page() + 1 })}
              >
                Next
              </Button>
            </div>
          </div>
        </Show>
      </Show>
    </Page>
  );
}

function asRows(result: Result): Rows {
  if (result.kind === "rows") return result;
  return {
    kind: "rows",
    truncated: false,
    columns: [
      { name: "Function", type: "string" },
      ...["Depth", "Self", "Inclusive", "Baseline"].map((name) => ({ name, type: "int" })),
    ],
    rows: result.frames.map((f) => [f.name, f.depth, f.self, f.inclusive, f.baseline ?? null]),
  };
}

function Overview(props: { item: Plugin; mark: string; data: Result }) {
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());
  const cursor = createTimeCursor();
  const [query, set] = useQuery({ budget: int(200, 50, 500) });
  const view = createMemo(() =>
    props.mark === "latency" ? { mark: props.mark, above: query().budget } : props.mark,
  );
  return (
    <>
      <div class={styles.preview}>
        <Visualization
          sandbox={sandbox}
          cursor={cursor}
          view={view()}
          data={props.data}
          select={() => {}}
        />
        <Show when={props.mark === "latency"}>
          <label class={styles.budget}>
            Latency budget
            <input
              type="range"
              min="50"
              max="500"
              step="10"
              value={query().budget}
              onInput={(e) => set({ budget: e.currentTarget.valueAsNumber }, { replace: true })}
            />
            <output>{query().budget} ms</output>
          </label>
        </Show>
      </div>
      <p>
        {props.item.kind === "custom"
          ? `WebAssembly visualizer loaded from ${props.item.file} (${props.item.wasm.byteLength.toLocaleString()} bytes).`
          : guides[props.item.projection].about}
      </p>
      <div class={styles.row}>
        <For each={asRows(props.data).columns}>
          {(column) => (
            <code>
              {column.name}{" "}
              <span>
                {column.type} {column.unit}
              </span>
            </code>
          )}
        </For>
      </div>
    </>
  );
}

function Detail(props: { item: Plugin }) {
  const { title, description, origin, mark, previewProjection } = entry(props.item);
  const [query, set] = useQuery({
    ...filters,
    tab: oneOf(
      tabs.map((t) => t.id),
      "overview",
    ),
  });
  const back = () => sections.Visualizers + encode(filters, query());
  const spike = createMemo(() => query().scenario === "Traffic spike");
  const data = createMemo(() => example(previewProjection, spike()));
  return (
    <Page
      parents={[{ label: "Visualizers", href: back() }]}
      title={title}
      badge={origin}
      actions={query().tab !== "source" && <Scenario />}
    >
      <p class={styles.description}>{description}</p>
      <Tabs
        label="Visualizer details"
        tabs={tabs}
        selected={query().tab}
        onSelect={(tab) => set({ tab })}
      >
        <div class={styles.details}>
          <Switch>
            <Match when={query().tab === "overview"}>
              <Overview item={props.item} mark={mark} data={data()} />
            </Match>
            <Match when={query().tab === "data"}>
              <div class={styles.data}>
                <Sample data={asRows(data())} />
              </div>
              <Show
                when={props.item.kind === "builtin" ? guides[props.item.projection].sql : undefined}
                fallback={<p>CPU profiles use sampled call stacks. Costs are in samples.</p>}
              >
                {(sql) => (
                  <>
                    <div class={styles.pager}>
                      <strong>Example query</strong>
                      <Button onClick={() => copy("query", sql())}>Copy SQL</Button>
                    </div>
                    <pre class={styles.code}>{sql()}</pre>
                  </>
                )}
              </Show>
            </Match>
            <Match when={query().tab === "source"}>
              <Show
                when={props.item.kind === "builtin" ? props.item : undefined}
                fallback={
                  props.item.kind === "custom" ? (
                    <div class={styles.pager}>
                      <strong>{props.item.file}</strong>
                      <span>
                        {props.item.wasm.byteLength.toLocaleString()} bytes (digest{" "}
                        {props.item.digest.slice(0, 12)})
                      </span>
                    </div>
                  ) : null
                }
              >
                {(builtin) => (
                  <>
                    <div class={styles.pager}>
                      <strong>{builtin().sourceFile}</strong>
                      <div class={styles.row}>
                        <Button onClick={() => copy("source", builtin().source)}>
                          Copy source
                        </Button>
                        <a
                          href={`data:text/plain;charset=utf-8,${encodeURIComponent(builtin().source)}`}
                          download={builtin().sourceFile}
                        >
                          Download {builtin().sourceFile}
                        </a>
                      </div>
                    </div>
                    <Source source={builtin().source} />
                  </>
                )}
              </Show>
            </Match>
          </Switch>
        </div>
      </Tabs>
    </Page>
  );
}

function Library() {
  return useRuntime().mode === "local" ? (
    <Gallery />
  ) : (
    <SignedIn>
      <Gallery />
    </SignedIn>
  );
}

function ExamplePage() {
  const params = useParams<{ id: string }>();
  const decoded = () => {
    try {
      return decodeURIComponent(params.id);
    } catch {
      return params.id;
    }
  };
  const content = () => (
    <Show
      when={plugin(decoded())}
      keyed
      fallback={
        decoded().includes("/") ? (
          <Page
            parents={[{ label: "Visualizers", href: sections.Visualizers }]}
            title="Visualizer not loaded"
          >
            <p>Load {decoded()} in this tab to view it.</p>
          </Page>
        ) : (
          <NotFound />
        )
      }
    >
      {(item) => <Detail item={item} />}
    </Show>
  );
  return useRuntime().mode === "local" ? content() : <SignedIn>{content()}</SignedIn>;
}

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: Library },
  { path: "/:id", component: ExamplePage },
];
