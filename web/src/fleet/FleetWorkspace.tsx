import { createMemo, Show } from "solid-js";

import { FlameGraph } from "../charts/flame/FlameGraph";
import { TimeSeries } from "../charts/TimeSeries";
import { createDock, DockView, type PaneSpec, type Preset } from "../dock/Dock";
import { group, split } from "../dock/layout";
import { createLoad, shown } from "../profiler/async";
import { toFlame } from "../profiler/model";
import { useWorkspaceChrome } from "../shell/chrome";
import { Button } from "../ui/Button";
import { EmptyState } from "../ui/States";
import { toast } from "../ui/Toast";
import { decode } from "../url";
import { useQuery } from "../useQuery";
import { createLive, type Live } from "./live";
import { closeSteps, formatValue } from "./model";
import { SCOPE, type Scope, viewScope } from "./scope";
import { describeScope, ScopeBar } from "./ScopeBar";
import type { StreamState } from "./stream";

import styles from "./fleet.module.css";

const copyLink = () => {
  navigator.clipboard.writeText(window.location.href).then(
    () => toast({ message: "Link copied", tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );
};

const later = (id: string, title: string): PaneSpec => ({
  id,
  title,
  render: () => <p class={styles.note}>{title} is not built yet.</p>,
});

interface ScopeProps {
  scope: Scope;
  set: (next: Partial<Scope>) => void;
}

/** Says plainly that the window holds nothing, and offers the ways out. */
function EmptyWindow(props: ScopeProps) {
  const sliced = () => props.scope.filter.length > 0 || props.scope.fn !== "";
  const widened = () => !SCOPE.range.equal(props.scope.range, SCOPE.range.fallback);
  return (
    <div class={styles.empty} data-empty-window>
      <EmptyState title="No samples in this window">
        <p>Nothing was recorded in {describeScope(props.scope)}.</p>
        <div class={styles.actions}>
          <Show when={widened()}>
            <Button onClick={() => props.set({ range: SCOPE.range.fallback })}>
              Show the last hour
            </Button>
          </Show>
          <Show when={sliced()}>
            <Button onClick={() => props.set({ filter: [], fn: "" })}>Clear filters</Button>
          </Show>
        </div>
      </EmptyState>
    </div>
  );
}

function OverTimePane(props: { live: Live } & ScopeProps) {
  const series = createMemo(() => {
    const answer = props.live.overTime();
    return (answer?.series ?? []).map((each) => {
      const { xs, ys } = closeSteps(answer?.timesMs ?? [], each.values, answer?.bucketNs ?? 0);
      return { id: each.label, label: each.display, xs, ys, kind: "step" as const };
    });
  });
  // The chart's zoom is the scope's window, so a brush is a URL change that Back undoes.
  const view = () => {
    const range = props.scope.range;
    return range.kind === "absolute" ? { x0: range.startMs, x1: range.endMs } : null;
  };
  const brushed = (next: { x0: number; x1: number } | null) => {
    if (next === null) {
      props.set({ range: SCOPE.range.fallback });
      return;
    }
    const startMs = Math.floor(next.x0);
    const endMs = Math.max(Math.ceil(next.x1), startMs + 1);
    props.set({ range: { kind: "absolute", startMs, endMs } });
  };
  return (
    <div class={styles.pane}>
      <Show
        when={props.live.overTime()}
        fallback={<p class={styles.note}>Waiting for the fleet…</p>}
      >
        {(answer) => (
          <Show
            when={answer().series.some((each) => each.values.some((value) => value > 0))}
            fallback={<EmptyWindow scope={props.scope} set={props.set} />}
          >
            <div class={styles.chart}>
              <TimeSeries
                label="Samples over time"
                series={series()}
                sync="fleet"
                view={view()}
                onView={brushed}
                yMin={0}
                formatY={(value) => formatValue(value, answer().unit)}
              />
            </div>
          </Show>
        )}
      </Show>
    </div>
  );
}

function FlamePane(props: { live: Live } & ScopeProps) {
  const data = createMemo(() => {
    const answer = props.live.flame();
    return answer && answer.tree.count > 0 ? toFlame(answer.tree, "all") : null;
  });
  return (
    <div class={styles.pane}>
      <Show when={props.live.flame()} fallback={<p class={styles.note}>Waiting for the fleet…</p>}>
        <Show when={data()} fallback={<EmptyWindow scope={props.scope} set={props.set} />}>
          {(flame) => <FlameGraph data={flame()} label="Fleet flamegraph" />}
        </Show>
      </Show>
    </div>
  );
}

const PRESETS: readonly Preset[] = [
  {
    id: "overview",
    label: "Overview",
    layout: split(
      "column",
      [
        group(["over-time"]),
        split(
          "row",
          [group(["machines", "breakdown"]), group(["flamegraph", "functions", "tree"])],
          [0.28, 0.72],
        ),
      ],
      [0.22, 0.78],
    ),
  },
  {
    id: "flame",
    label: "Flamegraph focus",
    layout: split("row", [group(["flamegraph", "tree"]), group(["functions"])], [0.65, 0.35]),
  },
];

/** What the stream is doing, in a few words. */
export function describeState(state: StreamState): string {
  switch (state.kind) {
    case "connecting": {
      return "Connecting…";
    }
    case "live": {
      const machines = state.watchedMachines;
      return machines > 0 ? `Live · ${machines} machine${machines === 1 ? "" : "s"}` : "Live";
    }
    case "reconnecting": {
      return `Reconnecting in ${Math.ceil(state.delayMs / 1000)}s`;
    }
    case "closed": {
      return state.status === 401
        ? "Sign in to see the fleet"
        : state.status === 403
          ? "You cannot see this fleet"
          : "Stopped";
    }
  }
}

/** /app/profiler/live: the fleet as it records, sliced by the scope in the URL. */
export function FleetWorkspace() {
  const [query, setQuery] = useQuery(SCOPE);
  const live = createLive(() => viewScope(query()));
  // New data can bring new dimension values, so the picker reloads once per minute of data.
  // A new scope clears the answers for a moment; the highest minute seen ignores that.
  const minute = createMemo((last?: number) =>
    Math.max(last ?? 0, Math.floor((live.overTime()?.newestDataNs ?? 0) / 60e9)),
  );
  // What to offer in the filter picker: everything seen in the window, whatever is filtered.
  const dimensions = createLoad(
    () => ({ org: query().org, range: query().range, minute: minute() }),
    (key, signal) =>
      live.client.query(
        "dimensions",
        { scope: viewScope({ ...decode(SCOPE, ""), org: key.org, range: key.range }) },
        signal,
      ),
  );
  const dock = createDock({
    workspace: "profiler",
    panes: [
      {
        id: "over-time",
        title: "Over Time",
        render: () => <OverTimePane live={live} scope={query()} set={setQuery} />,
      },
      later("machines", "By Machine"),
      later("breakdown", "Breakdown"),
      {
        id: "flamegraph",
        title: "Flamegraph",
        render: () => <FlamePane live={live} scope={query()} set={setQuery} />,
      },
      later("functions", "Top Functions"),
      later("tree", "Call Tree"),
    ],
    presets: PRESETS,
  });
  useWorkspaceChrome({
    menus: [
      {
        label: "File",
        items: [{ kind: "item", id: "copy-link", label: "Copy link", run: copyLink }],
      },
      { label: "View", items: dock.viewItems() },
    ],
  });
  const state = () => live.state();
  return (
    <div class={styles.frame}>
      <h1 class="visually-hidden">Live fleet</h1>
      <div class={styles.bar}>
        <ScopeBar scope={query()} dimensions={shown(dimensions())} set={setQuery} />
        <output
          data-stream
          class={[
            styles.status,
            state().kind === "live" ? styles.live : "",
            state().kind === "reconnecting" ? styles.trouble : "",
          ]}
          aria-live="polite"
        >
          {describeState(state())}
        </output>
      </div>
      <DockView dock={dock} label="Live fleet panes" />
    </div>
  );
}
