import type { JSX } from "@solidjs/web";
import { createEffect, lazy, Loading, onSettled, Show, untrack } from "solid-js";

import { createDock, type Dock, DockView, type PaneSpec, type Preset } from "../dock/Dock";
import { group, split } from "../dock/layout";
import { AppPage } from "../pages/Placeholder";
import { useRuntime } from "../runtime";
import { useWorkspaceChrome, type WorkspaceMenu } from "../shell/chrome";
import type { Command } from "../ui/commands";
import { toast } from "../ui/Toast";
import { int, text } from "../url";
import { useQuery } from "../useQuery";
import { useLocalConnection } from "./connection";
import { ConnectionBar } from "./ConnectionBar";
import { BreakpointsPane } from "./panes/Breakpoints";
import { ConsolePane } from "./panes/Console";
import { DisassemblyPane } from "./panes/Disassembly";
import { CallStack, Output, RunToolbar, Stops, Tasks, Threads } from "./panes/Execution";
import { MemoryPane } from "./panes/Memory";
import { ModulesPane, SignalsPane } from "./panes/Program";
import { type Focus, SourcePane } from "./panes/Source";
import { RegistersPane, VariablesPane, WatchPane } from "./panes/Values";
import { createDebugSession, type DebugSession } from "./session";

import pages from "../pages/pages.module.css";
import styles from "./panes.module.css";

const copy = (value: string, done: string) =>
  navigator.clipboard.writeText(value).then(
    () => toast({ message: done, tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );

const FOCUS = { src: text(), line: int(0) };

// Renderers and their sandbox load with the pane, not with the workspace.
const DrawingsPane = lazy(() => import("./panes/Drawings"), { export: "DrawingsPane" });

/** Every pane, keyed by id. */
const of = (id: string, title: string, render: () => JSX.Element): PaneSpec => ({
  id,
  title,
  render,
});

function panes(
  session: DebugSession,
  focus: () => Focus,
  setFocus: (next: Focus) => void,
  showMemory: (address: string) => void,
): PaneSpec[] {
  const values = { session, showMemory };
  return [
    of("source", "Source", () => (
      <SourcePane session={session} focus={focus} setFocus={setFocus} />
    )),
    of("disassembly", "Disassembly", () => <DisassemblyPane session={session} />),
    of("console", "Console", () => <ConsolePane session={session} />),
    of("output", "Output", () => <Output session={session} />),
    of("variables", "Variables", () => <VariablesPane {...values} />),
    of("watch", "Watch", () => <WatchPane {...values} />),
    of("drawings", "Drawings", () => (
      <Loading fallback={<p class={styles.empty}>Loading drawings…</p>}>
        <DrawingsPane session={session} />
      </Loading>
    )),
    of("memory", "Memory", () => <MemoryPane session={session} />),
    of("registers", "Registers", () => <RegistersPane {...values} />),
    of("stack", "Call Stack", () => <CallStack session={session} />),
    of("stops", "Stops", () => <Stops session={session} />),
    of("threads", "Threads", () => <Threads session={session} />),
    of("tasks", "Tasks", () => <Tasks session={session} />),
    of("breakpoints", "Breakpoints", () => (
      <BreakpointsPane session={session} setFocus={setFocus} />
    )),
    of("signals", "Signals", () => <SignalsPane session={session} />),
    of("modules", "Modules", () => <ModulesPane session={session} />),
  ];
}

/** Runtime state gets most of the screen; the debugger inspects a process, it does not edit. */
export const DEBUG_PRESETS: readonly Preset[] = [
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
        split("column", [
          group(["stack", "stops"]),
          group(["threads", "tasks", "breakpoints", "signals", "modules"]),
        ]),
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
        split("column", [
          group(["stack", "stops"]),
          group(["threads", "tasks", "breakpoints", "signals", "modules"]),
        ]),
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
          group(["stack", "stops", "threads", "tasks", "breakpoints", "signals", "modules"]),
        ]),
      ],
      [0.6, 0.4],
    ),
  },
];

const control = (id: string, label: string, shortcut: string, run: () => void) => ({
  kind: "item" as const,
  id,
  label,
  shortcut,
  run,
});

function runKeys(session: DebugSession) {
  const onKey = (event: KeyboardEvent) => {
    // A viewer's keys would only be refused, so leave them to the page.
    if (
      !session.canControl() ||
      event.altKey ||
      event.metaKey ||
      (event.ctrlKey && event.key !== "F5")
    ) {
      return;
    }
    const stopped = session.status() === "stopped";
    let handled = true;
    switch (event.key) {
      case "F5":
        if (event.ctrlKey && event.shiftKey) {
          session.run.restart();
        } else if (event.shiftKey) {
          session.run.stop();
        } else if (session.status() === "loaded") {
          session.run.start();
        } else if (stopped) {
          session.run.continue();
        }
        break;
      case "F6":
        session.run.pause();
        break;
      case "F10":
        if (stopped) {
          session.run.step("next");
        }
        break;
      case "F11":
        if (stopped) {
          session.run.step(event.shiftKey ? "stepOut" : "stepIn");
        }
        break;
      default:
        handled = false;
    }
    if (handled) {
      event.preventDefault();
    }
  };
  onSettled(() => {
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });
}

function LocalDebugger(props: { title: string; role: "control" | "view" | null }) {
  // Read once: a connection lives as long as the page, and a prop getter would make a new one.
  const connection = useLocalConnection(untrack(() => props.role));
  const session = createDebugSession(connection);
  const [query, setQuery] = useQuery(FOCUS);
  const focus = (): Focus => query();
  const setFocus = (next: Focus) => setQuery(next, { replace: true });
  // Each stop or frame pick moves the view to it, except the first: a shared link opened on a
  // stopped program keeps the place it points at.
  let keepLink = untrack(() => query().src !== "");
  createEffect(
    () => {
      const frame = session.frame();
      return frame ? { key: `${session.epoch()}:${frame.id}`, frame } : null;
    },
    (now) => {
      if (now === null) {
        return;
      }
      if (keepLink) {
        keepLink = false;
        return;
      }
      setFocus({ src: now.frame.source?.path ?? "", line: now.frame.line });
    },
  );
  // The dock is made below; Mem buttons only run after it exists.
  let dock: Dock | undefined;
  const showMemory = (address: string) => {
    session.setMemoryAt(address);
    dock?.show("memory");
  };
  dock = createDock({
    workspace: "debugger",
    panes: panes(session, focus, setFocus, showMemory),
    presets: DEBUG_PRESETS,
  });
  runKeys(session);

  const viewLink = () => {
    const state = connection.state();
    const link = state.kind === "open" ? state.hello.links?.view : undefined;
    if (link === undefined) {
      toast({ message: "Only the person controlling the session can share it", tone: "err" });
      return;
    }
    copy(link, "View-only link copied").catch(() => {});
  };

  const menus: WorkspaceMenu[] = [
    {
      label: "File",
      items: [
        {
          kind: "item",
          id: "copy-link",
          label: "Copy link",
          shortcut: "Ctrl+Shift+C",
          run: () => {
            copy(window.location.href, "Link copied").catch(() => {});
          },
        },
        { kind: "item", id: "copy-view-link", label: "Copy view-only link", run: viewLink },
        {
          kind: "item",
          id: "new-session",
          label: "New debug session…",
          run: () => window.location.assign("/app/debug/start"),
        },
      ],
    },
    { label: "View", items: dock.viewItems() },
    {
      label: "Debug",
      items: [
        control("continue", "Continue", "F5", session.run.continue),
        control("pause", "Pause", "F6", session.run.pause),
        control("step-over", "Step over", "F10", () => session.run.step("next")),
        control("step-into", "Step into", "F11", () => session.run.step("stepIn")),
        control("step-out", "Step out", "Shift+F11", () => session.run.step("stepOut")),
        control("restart", "Restart", "Ctrl+Shift+F5", session.run.restart),
        control("stop", "Stop", "Shift+F5", session.run.stop),
      ],
    },
  ];
  const commands: Command[] = [
    {
      id: "dbg-continue",
      title: "Continue",
      group: "Debug",
      shortcut: "F5",
      run: session.run.continue,
    },
    { id: "dbg-pause", title: "Pause", group: "Debug", shortcut: "F6", run: session.run.pause },
    {
      id: "dbg-step-over",
      title: "Step over",
      group: "Debug",
      shortcut: "F10",
      run: () => session.run.step("next"),
    },
    {
      id: "dbg-step-into",
      title: "Step into",
      group: "Debug",
      shortcut: "F11",
      run: () => session.run.step("stepIn"),
    },
    {
      id: "dbg-step-out",
      title: "Step out",
      group: "Debug",
      shortcut: "Shift+F11",
      run: () => session.run.step("stepOut"),
    },
  ];
  useWorkspaceChrome({ menus, commands });

  return (
    <div class={pages.workspace}>
      <h1 class="visually-hidden">{props.title}</h1>
      <ConnectionBar connection={connection} />
      <RunToolbar session={session} />
      <DockView dock={dock} label={`${props.title} panes`} />
    </div>
  );
}

/** /app/debug/s/:session. Local sessions come from microscope web; cloud ones arrive in Epic 10. */
export function DebugWorkspace(props: { session: string }) {
  const runtime = useRuntime();
  const title = () => `Debug session ${props.session}`;
  return (
    <Show
      when={runtime.mode === "local" ? runtime.local : null}
      fallback={
        <AppPage title={title()}>
          <p class={styles.empty}>Remote debug sessions are not available on this server yet.</p>
        </AppPage>
      }
    >
      {(local) => <LocalDebugger title={title()} role={local().role} />}
    </Show>
  );
}
