import { createMemo, untrack } from "solid-js";

import { createDock, definePanes, DockView } from "../dock/Dock";
import { activate, open } from "../dock/layout";
import { createLoad, shown } from "../profiler/async";
import { profilerProduct } from "../profiler/product";
import { useWorkspaceChrome } from "../shell/chrome";
import { toast } from "../ui/Toast";
import { decode } from "../url";
import { useQuery } from "../useQuery";
import { createLive, describeState, following } from "./live";
import type { Workspace } from "./panes/common";
import { FlamePane, FunctionsPane, TreePane } from "./panes/profile";
import { BreakdownPane, MachinesPane, OverTimePane } from "./panes/time";
import { layoutForm } from "./saved";
import { type Saved, useSavedControls } from "./SavedControls";
import { SCOPE, viewScope } from "./scope";
import { ScopeBar } from "./ScopeBar";
import { PANE, PRESETS, VIEW } from "./view";

import styles from "./fleet.module.css";

const FLEET_PANES = definePanes<Workspace>({ product: profilerProduct }, [
  { id: PANE.overTime, title: "Over Time", render: (ws) => <OverTimePane ws={ws} /> },
  { id: PANE.machines, title: "By Machine", render: (ws) => <MachinesPane ws={ws} /> },
  { id: PANE.breakdown, title: "Breakdown", render: (ws) => <BreakdownPane ws={ws} /> },
  { id: PANE.flame, title: "Flamegraph", render: (ws) => <FlamePane ws={ws} /> },
  { id: PANE.functions, title: "Top Functions", render: (ws) => <FunctionsPane ws={ws} /> },
  { id: PANE.tree, title: "Call Tree", render: (ws) => <TreePane ws={ws} /> },
]);

const copyLink = () => {
  navigator.clipboard.writeText(window.location.href).then(
    () => toast({ message: "Link copied", tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );
};

/**
 * /app/profiler/live: the fleet as it records, sliced by the scope in the URL. A saved
 * dashboard or session opens the same workspace with its own name and controls.
 */
export function FleetWorkspace(props: { saved?: Saved }) {
  const saved: Saved = untrack(() => props.saved ?? { kind: "live" });
  const [query, setQuery] = useQuery(SCOPE);
  const [view, setView] = useQuery(VIEW);
  const live = createLive(
    () => viewScope(query()),
    () => view().bd,
    saved.kind === "session" ? saved.session.id : null,
  );
  // New data can bring new dimension values, so the picker reloads once per minute of data.
  // A new scope clears the answers for a moment; the highest minute seen ignores that.
  const minute = createMemo((last?: number) =>
    Math.max(last ?? 0, Math.floor((live.byMachine()?.newestDataNs ?? 0) / 60e9)),
  );
  // What to offer in the filter picker: everything seen in the window, whatever is filtered.
  // A pinned session's id lets services read its blocks past retention here too.
  const dimensions = createLoad(
    () => ({ org: query().org, range: query().range, minute: minute() }),
    async (key, signal) => ({
      org: key.org,
      answer: await live.client.query(
        "dimensions",
        {
          scope: viewScope({ ...decode(SCOPE, ""), org: key.org, range: key.range }),
          ...(saved.kind === "session" ? { session_id: saved.session.id } : {}),
        },
        signal,
      ),
    }),
  );
  // The last answer stands in while the next minute's loads, but never for another org, and
  // not once a load fails, which may mean the person cannot see this org.
  const knownDimensions = () => {
    const state = dimensions();
    const last = state.kind === "error" ? null : shown(state);
    return last !== null && last.org === query().org ? last.answer : null;
  };

  // The layout lives in the URL. Its text is what changes, so other URL changes do not
  // hand the dock a fresh copy of the same layout.
  const layoutText = createMemo(() => VIEW.layout.format(view().layout));
  const dock = createDock({
    panes: FLEET_PANES,
    context: () => ws,
    presets: PRESETS,
    store: {
      read: () => VIEW.layout.parse(layoutText()) ?? VIEW.layout.fallback,
      write: (layout) => setView({ layout }, { replace: true }),
    },
  });

  const ws: Workspace = {
    live,
    scope: query,
    setScope: setQuery,
    view,
    setView,
    dimensions: knownDimensions,
    showFlame: (path, q) => {
      // One URL change, so the zoom and the tab land together.
      setView({ fg: path, q, layout: activate(open(dock.layout(), PANE.flame), PANE.flame) });
      dock.setFocus(PANE.flame);
    },
  };

  const controls = useSavedControls({
    saved,
    org: () => query().org,
    form: () => ({
      scope: viewScope(query()),
      layout: layoutForm({ layout: dock.layout(), tree: view().tree, bd: view().bd }),
    }),
  });

  useWorkspaceChrome({
    menus: [
      {
        label: "File",
        items: [
          { kind: "item", id: "copy-link", label: "Copy link", run: copyLink },
          ...controls.items,
        ],
      },
      { label: "View", items: dock.viewItems() },
    ],
  });
  const state = () => live.state();
  return (
    <div class={styles.frame}>
      <h1 class="visually-hidden">
        {saved.kind === "dashboard"
          ? `Dashboard ${saved.dashboard.name}`
          : saved.kind === "session"
            ? "Investigation session"
            : "Live fleet"}
      </h1>
      <div class={styles.bar}>
        {controls.bar()}
        <ScopeBar
          scope={query()}
          dimensions={ws.dimensions()}
          noBaseline={live.flame()?.tree.baseWeight === null}
          set={setQuery}
        />
        <output
          data-stream
          class={[
            styles.status,
            following(state(), query()) ? styles.live : "",
            state().kind === "reconnecting" ? styles.trouble : "",
          ]}
          aria-live="polite"
        >
          {describeState(state(), query())}
        </output>
      </div>
      <DockView dock={dock} label="Live fleet panes" />
    </div>
  );
}
