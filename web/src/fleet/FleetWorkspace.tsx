import { createMemo, Show } from "solid-js";

import { FlameGraph } from "../charts/flame/FlameGraph";
import { TimeSeries } from "../charts/TimeSeries";
import { createDock, DockView, type PaneSpec, type Preset } from "../dock/Dock";
import { group, split } from "../dock/layout";
import { toFlame } from "../profiler/model";
import { useWorkspaceChrome } from "../shell/chrome";
import { toast } from "../ui/Toast";
import { useQuery } from "../useQuery";
import { createLive, type Live } from "./live";
import { closeSteps, formatValue } from "./model";
import { SCOPE, viewScope } from "./scope";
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

function OverTimePane(props: { live: Live }) {
  const series = createMemo(() => {
    const answer = props.live.overTime();
    return (answer?.series ?? []).map((each) => {
      const { xs, ys } = closeSteps(answer?.timesMs ?? [], each.values, answer?.bucketNs ?? 0);
      return { id: each.label, label: each.display, xs, ys, kind: "step" as const };
    });
  });
  return (
    <div class={styles.pane}>
      <Show
        when={props.live.overTime()}
        fallback={<p class={styles.note}>Waiting for the fleet…</p>}
      >
        {(answer) => (
          <Show
            when={answer().series.length > 0}
            fallback={<p class={styles.note}>No samples in this time window.</p>}
          >
            <div class={styles.chart}>
              <TimeSeries
                label="Samples over time"
                series={series()}
                sync="fleet"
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

function FlamePane(props: { live: Live }) {
  const data = createMemo(() => {
    const answer = props.live.flame();
    return answer && answer.tree.count > 0 ? toFlame(answer.tree, "all") : null;
  });
  return (
    <div class={styles.pane}>
      <Show when={props.live.flame()} fallback={<p class={styles.note}>Waiting for the fleet…</p>}>
        <Show when={data()} fallback={<p class={styles.note}>No samples in this time window.</p>}>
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
  const [query] = useQuery(SCOPE);
  const live = createLive(() => viewScope(query()));
  const dock = createDock({
    workspace: "profiler",
    panes: [
      { id: "over-time", title: "Over Time", render: () => <OverTimePane live={live} /> },
      later("machines", "By Machine"),
      later("breakdown", "Breakdown"),
      { id: "flamegraph", title: "Flamegraph", render: () => <FlamePane live={live} /> },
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
