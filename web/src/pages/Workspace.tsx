import { Show } from "solid-js";

import { type Connection, useLocalConnection } from "../debugger/connection";
import { ConnectionBar } from "../debugger/ConnectionBar";
import { createDock, DockView, type PaneSpec, type Preset } from "../dock/Dock";
import { group, split } from "../dock/layout";
import { useRuntime } from "../runtime";
import { useWorkspaceChrome, type WorkspaceMenu } from "../shell/chrome";
import { toast } from "../ui/Toast";

import styles from "./pages.module.css";

const copyLink = () => {
  navigator.clipboard.writeText(window.location.href).then(
    () => toast({ message: "Link copied", tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );
};

/** Copies the link that lets someone on the network watch without controlling. */
const copyViewLink = (connection: Connection) => () => {
  const state = connection.state();
  const link = state.kind === "open" ? state.hello.links?.view : undefined;
  if (link === undefined) {
    toast({ message: "Only the person controlling the session can share it", tone: "err" });
    return;
  }
  navigator.clipboard.writeText(link).then(
    () => toast({ message: "View-only link copied", tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );
};

const soon = (id: string, label: string, shortcut?: string) => ({
  kind: "item" as const,
  id,
  label,
  disabled: true,
  ...(shortcut ? { shortcut } : {}),
  run: () => {},
});

const pane = (id: string, title: string, epic: number): PaneSpec => ({
  id,
  title,
  render: () => (
    <p class={styles.paneNote}>
      {title} fills in epic {epic}.
    </p>
  ),
});

const DEBUG_PANES: readonly PaneSpec[] = [
  pane("source", "Source", 4),
  pane("disassembly", "Disassembly", 4),
  pane("console", "Console", 4),
  pane("output", "Output", 4),
  pane("variables", "Variables", 4),
  pane("watch", "Watch", 4),
  pane("drawings", "Drawings", 4),
  pane("memory", "Memory", 4),
  pane("registers", "Registers", 4),
  pane("stack", "Call Stack", 4),
  pane("stops", "Stops", 4),
  pane("threads", "Threads", 4),
  pane("tasks", "Tasks", 4),
  pane("breakpoints", "Breakpoints", 4),
];

/** Runtime state gets most of the screen; the debugger inspects a process, it does not edit. */
const DEBUG_PRESETS: readonly Preset[] = [
  {
    id: "runtime",
    label: "Runtime first",
    layout: split(
      "row",
      [
        split(
          "column",
          [group(["source", "disassembly"]), group(["console", "output"])],
          [0.55, 0.45],
        ),
        split("column", [
          group(["variables", "watch"]),
          group(["drawings", "memory", "registers"]),
        ]),
        split("column", [group(["stack", "stops"]), group(["threads", "tasks", "breakpoints"])]),
      ],
      [0.3, 0.42, 0.28],
    ),
  },
  {
    id: "low-level",
    label: "Low level",
    layout: split(
      "row",
      [
        split(
          "column",
          [group(["disassembly", "source"]), group(["console", "output"])],
          [0.6, 0.4],
        ),
        split("column", [
          group(["registers", "variables", "watch"]),
          group(["memory", "drawings"]),
        ]),
        split("column", [group(["stack", "stops"]), group(["threads", "tasks", "breakpoints"])]),
      ],
      [0.36, 0.38, 0.26],
    ),
  },
  {
    id: "code",
    label: "Code focus",
    layout: split(
      "row",
      [
        split(
          "column",
          [group(["source", "disassembly"]), group(["console", "output"])],
          [0.7, 0.3],
        ),
        split("column", [
          group(["variables", "watch", "drawings", "memory", "registers"]),
          group(["stack", "stops", "threads", "tasks", "breakpoints"]),
        ]),
      ],
      [0.6, 0.4],
    ),
  },
];

const profilerPanes = (cloud: boolean): PaneSpec[] => [
  pane("over-time", "Over Time", cloud ? 9 : 5),
  ...(cloud ? [pane("machines", "By Machine", 9), pane("breakdown", "Breakdown", 9)] : []),
  ...(cloud ? [] : [pane("timeline", "Timeline", 5)]),
  pane("flamegraph", "Flamegraph", cloud ? 9 : 5),
  pane("functions", "Top Functions", cloud ? 9 : 5),
  pane("tree", "Call Tree", cloud ? 9 : 5),
];

const profilerPresets = (cloud: boolean): Preset[] => [
  {
    id: "overview",
    label: "Overview",
    layout: split(
      "column",
      [
        group(["over-time"]),
        split(
          "row",
          [
            group(cloud ? ["machines", "breakdown"] : ["timeline"]),
            group(["flamegraph", "functions", "tree"]),
          ],
          [0.28, 0.72],
        ),
      ],
      [0.2, 0.8],
    ),
  },
  {
    id: "flame",
    label: "Flamegraph focus",
    layout: split("row", [group(["flamegraph", "tree"]), group(["functions"])], [0.65, 0.35]),
  },
];

/**
 * A workspace's frame: it owns the top bar's menu slot while mounted and lays out its panes
 * in a dock. The debugger and profiler fill the panes in later epics.
 */
export function WorkspaceFrame(props: { kind: "debugger" | "profiler"; title: string }) {
  const runtime = useRuntime();
  const cloud = runtime.mode === "cloud";
  const debug = props.kind === "debugger";
  // The cloud relay joins in epic 10; until then only the local server has a session.
  const connection =
    debug && runtime.mode === "local" ? useLocalConnection(runtime.local.role) : null;
  const dock = createDock(
    debug
      ? { workspace: "debugger", panes: DEBUG_PANES, presets: DEBUG_PRESETS }
      : {
          workspace: cloud ? "profiler" : "profiler-local",
          panes: profilerPanes(cloud),
          presets: profilerPresets(cloud),
        },
  );
  const view: WorkspaceMenu = { label: "View", items: dock.viewItems() };
  const menus: WorkspaceMenu[] = debug
    ? [
        {
          label: "File",
          items: [
            { kind: "item", id: "copy-link", label: "Copy link", run: copyLink },
            ...(connection
              ? [
                  {
                    kind: "item" as const,
                    id: "copy-view-link",
                    label: "Copy view-only link",
                    run: copyViewLink(connection),
                  },
                ]
              : []),
            soon("new-session", "New debug session…", "Ctrl+N"),
            soon("attach", "Attach to process…"),
          ],
        },
        view,
        {
          label: "Debug",
          items: [
            soon("continue", "Continue", "F5"),
            soon("step-over", "Step over", "F10"),
            soon("step-into", "Step into", "F11"),
          ],
        },
      ]
    : [
        {
          label: "File",
          items: [
            { kind: "item", id: "copy-link", label: "Copy link", run: copyLink },
            soon("open-capture", "Open capture…"),
          ],
        },
        view,
        {
          label: "Profile",
          items: [soon("diff", "Compare with…"), ...(cloud ? [soon("pin", "Pin session")] : [])],
        },
      ];
  useWorkspaceChrome({ menus });
  return (
    <div class={styles.workspace}>
      <h1 class="visually-hidden">{props.title}</h1>
      <Show when={connection}>{(live) => <ConnectionBar connection={live()} />}</Show>
      <DockView dock={dock} label={`${props.title} panes`} />
    </div>
  );
}
