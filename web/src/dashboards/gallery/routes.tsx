import { type RouteDefinition, useParams } from "@solidjs/router";
import { createMemo, For, lazy, Match, onCleanup, Show, Switch } from "solid-js";

import { SignedIn } from "../../auth/SignedIn";
import { HomeFrame } from "../../home/Home";
import { ownerFilter, sections } from "../../home/sections";
import { NotFound } from "../../pages/Placeholder";
import { useRuntime } from "../../runtime";
import { useBreadcrumbs } from "../../shell/chrome";
import { Button } from "../../ui/Button";
import { DetailHeader } from "../../ui/MasterDetail";
import { Select } from "../../ui/Select";
import { EmptyState } from "../../ui/States";
import { Tabs } from "../../ui/Tabs";
import { copy } from "../../ui/Toast";
import { encode, int, oneOf, text } from "../../url";
import { useQuery } from "../../useQuery";
import { Sandbox } from "../../visualize/sandbox";
import { guides } from "../editor/guide";
import { Sample } from "../editor/QuerySection";
import type { Result, Rows } from "../model";
import { bundled, type Plugin } from "../packages";
import type { Projection } from "../packages/project";
import { levelHeight } from "../packages/tree";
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
const categories = ["All categories", ...new Set(ids.map((id) => catalog[id][1]))];
const scenarios = ["Traffic spike", "Steady traffic"];
const filters = {
  ...ownerFilter,
  q: text(),
  category: oneOf(categories, "All categories"),
  scenario: oneOf(scenarios, "Traffic spike"),
  page: int(1, 1, ids.length),
};
const tabs = ["Overview", "Data", "Source"].map((label) => ({ label, id: label.toLowerCase() }));
const pageSize = 9;

function Scenario() {
  const [query, set] = useQuery(filters);
  return (
    <div class={styles.row}>
      <span>Example data</span>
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
  useBreadcrumbs(() => ({ current: "Visualizers" }));
  const [query, set] = useQuery(filters);
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());
  const matches = createMemo(() => {
    const { q, category } = query();
    const term = q.trim().toLowerCase();
    return ids.filter(
      (id) =>
        (category === "All categories" || category === catalog[id][1]) &&
        [id, ...catalog[id], guides[id].about].join(" ").toLowerCase().includes(term),
    );
  });
  const page = () => Math.min(query().page, Math.ceil(matches().length / pageSize) || 1);
  const start = () => (page() - 1) * pageSize;
  const visible = createMemo(() => matches().slice(start(), start() + pageSize));
  const spike = createMemo(() => query().scenario === "Traffic spike");
  return (
    <>
      <DetailHeader title="Visualizers" badge={`${ids.length} built-in`} actions={<Scenario />} />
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
            <Button onClick={() => set({ q: "", category: "All categories", page: 1 })}>
              Clear filters
            </Button>
          </EmptyState>
        }
      >
        <div class={styles.grid}>
          <For each={visible()}>
            {(id) => {
              const [name, , description] = catalog[id];
              const data = createMemo(() => example(id, spike()));
              return (
                <a
                  class={styles.tile}
                  href={`${sections.Visualizers}/${id}${encode(filters, query())}`}
                >
                  <div class={styles.thumbnail} inert aria-hidden="true">
                    <Visualization
                      sandbox={sandbox}
                      view={id}
                      data={data()}
                      viewportHeight={
                        data().kind === "tree" ? 4 * levelHeight : id === "line" ? 80 : 96
                      }
                      select={() => {}}
                    />
                  </div>
                  <strong>{name}</strong>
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
    </>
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

function Overview(props: { id: Projection; data: Result }) {
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());
  const cursor = createTimeCursor();
  const [query, set] = useQuery({ budget: int(200, 50, 500) });
  const view = createMemo(() =>
    props.id === "latency" ? { mark: props.id, above: query().budget } : props.id,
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
        <Show when={props.id === "latency"}>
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
      <p>{guides[props.id].about}</p>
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
  const id = props.item.projection;
  const [title, , description] = catalog[id];
  const [query, set] = useQuery({
    ...filters,
    tab: oneOf(
      tabs.map((t) => t.id),
      "overview",
    ),
  });
  const back = () => sections.Visualizers + encode(filters, query());
  useBreadcrumbs(() => ({ parents: [{ label: "Visualizers", href: back() }], current: title }));
  const spike = createMemo(() => query().scenario === "Traffic spike");
  const data = createMemo(() => example(id, spike()));
  return (
    <div class={styles.page}>
      <div>
        <a href={back()}>‹ Back to gallery</a>
      </div>
      <DetailHeader
        title={title}
        badge="Built-in"
        actions={query().tab !== "source" && <Scenario />}
      />
      <p class={styles.description}>{description}</p>
      <Tabs
        label="Visualizer details"
        tabs={tabs}
        selected={query().tab}
        onSelect={(tab) => set({ tab })}
      >
        <Switch>
          <Match when={query().tab === "overview"}>
            <Overview id={id} data={data()} />
          </Match>
          <Match when={query().tab === "data"}>
            <div class={styles.data}>
              <Sample data={asRows(data())} />
            </div>
            <Show
              when={guides[id].sql}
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
            <div class={styles.pager}>
              <strong>{id}.js</strong>
              <div class={styles.row}>
                <Button onClick={() => copy("source", props.item.source)}>Copy source</Button>
                <a
                  href={`data:text/javascript;charset=utf-8,${encodeURIComponent(props.item.source)}`}
                  download={`${id}.js`}
                >
                  Download {id}.js
                </a>
              </div>
            </div>
            <Source source={props.item.source} />
          </Match>
        </Switch>
      </Tabs>
    </div>
  );
}

function Library() {
  return useRuntime().mode === "local" ? (
    <div class={styles.page}>
      <Gallery />
    </div>
  ) : (
    <SignedIn>
      <HomeFrame section="Visualizers">
        <Gallery />
      </HomeFrame>
    </SignedIn>
  );
}

function ExamplePage() {
  const params = useParams<{ id: string }>();
  const content = () => (
    <Show when={bundled.get(params.id)} keyed fallback={<NotFound />}>
      {(item) => <Detail item={item} />}
    </Show>
  );
  return useRuntime().mode === "local" ? content() : <SignedIn>{content()}</SignedIn>;
}

export const routes: readonly RouteDefinition[] = [
  { path: "/", component: Library },
  { path: "/:id", component: ExamplePage },
];
