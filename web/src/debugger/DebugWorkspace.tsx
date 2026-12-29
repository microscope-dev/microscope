import type { JSX } from "@solidjs/web";
import { createEffect, lazy, Loading, onSettled, untrack } from "solid-js";

import {
  createDock,
  definePanes,
  type Dock,
  DockView,
  type PaneDef,
  type Preset,
} from "../dock/Dock";
import { group, split } from "../dock/layout";
import { useRuntime } from "../runtime";
import { type WorkspaceMenu, WorkspaceMenus } from "../shell/WorkspaceMenus";
import { toast } from "../ui/Toast";
import { int, text } from "../url";
import { useQuery } from "../useQuery";
import { type Connection, useLocalConnection } from "./connection";
import { ConnectionBar } from "./ConnectionBar";
import { BreakpointsPane } from "./panes/Breakpoints";
import { ConsolePane } from "./panes/Console";
import { DisassemblyPane } from "./panes/Disassembly";
import { CallStack, Output, RunToolbar, Stops, Tasks, Threads } from "./panes/Execution";
import { MemoryPane } from "./panes/Memory";
import { ModulesPane, SignalsPane } from "./panes/Program";
import { type Focus, SourcePane } from "./panes/Source";
import { RegistersPane, VariablesPane, WatchPane } from "./panes/Values";
import { debuggerProduct } from "./product";
import { createDebugSession, type DebugSession } from "./session";

import styles from "./panes.module.css";

const copy = (value: string, done: string) =>
  navigator.clipboard.writeText(value).then(
    () => toast({ message: done, tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );

const FOCUS = { src: text(), line: int(0) };

// Renderers and their sandbox load with the pane, not with the workspace.
const DrawingsPane = lazy(() => import("./panes/Drawings"), { export: "DrawingsPane" });

/** What the debugger's panes render with. */
interface PaneContext {
  session: DebugSession;
  focus: () => Focus;
  setFocus: (next: Focus) => void;
  showMemory: (address: string) => void;
}

const of = (
  id: string,
  title: string,
  render: (context: PaneContext) => JSX.Element,
): PaneDef<PaneContext> => ({ id, title, render });

const PANES = definePanes({ product: debuggerProduct }, [
  of("source", "Source", (c) => (
    <SourcePane session={c.session} focus={c.focus} setFocus={c.setFocus} />
  )),
  of("disassembly", "Disassembly", (c) => <DisassemblyPane session={c.session} />),
  of("console", "Console", (c) => <ConsolePane session={c.session} />),
  of("output", "Output", (c) => <Output session={c.session} />),
  of("variables", "Variables", (c) => (
    <VariablesPane session={c.session} showMemory={c.showMemory} />
  )),
  of("watch", "Watch", (c) => <WatchPane session={c.session} showMemory={c.showMemory} />),
  of("drawings", "Drawings", (c) => (
    <Loading fallback={<p class={styles.empty}>Loading drawings…</p>}>
      <DrawingsPane session={c.session} />
    </Loading>
  )),
  of("memory", "Memory", (c) => <MemoryPane session={c.session} />),
  of("registers", "Registers", (c) => (
    <RegistersPane session={c.session} showMemory={c.showMemory} />
  )),
  of("stack", "Call Stack", (c) => <CallStack session={c.session} />),
  of("stops", "Stops", (c) => <Stops session={c.session} />),
  of("threads", "Threads", (c) => <Threads session={c.session} />),
  of("tasks", "Tasks", (c) => <Tasks session={c.session} />),
  of("breakpoints", "Breakpoints", (c) => (
    <BreakpointsPane session={c.session} setFocus={c.setFocus} />
  )),
  of("signals", "Signals", (c) => <SignalsPane session={c.session} />),
  of("modules", "Modules", (c) => <ModulesPane session={c.session} />),
]);

const DEBUG_PRESETS: readonly Preset[] = [
  {
    id: "balanced",
    label: "Balanced",
    layout: split(
      "row",
      [
        split("column", [group(["source"]), group(["console", "output"])], [0.72, 0.28]),
        split(
          "column",
          [
            group(["variables", "watch", "drawings", "registers"]),
            group(["stack", "breakpoints", "threads", "tasks"]),
          ],
          [0.61, 0.39],
        ),
      ],
      [0.63, 0.37],
    ),
  },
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

/** A Debug menu item, dimmed while it cannot run. */
const control = (
  id: string,
  label: string,
  shortcut: string,
  allowed: () => boolean,
  run: () => void,
) => ({
  kind: "item" as const,
  id,
  label,
  shortcut,
  // Read when the menu and palette draw, so they follow the session.
  get disabled() {
    return !allowed();
  },
  run,
});

/**
 * F5, F6, F10, F11 and their Shift and Ctrl forms, as in other debuggers. They work from text
 * fields too, since they type nothing; a key that does nothing now stays the browser's, so F5
 * still reloads a page with nothing to continue. While the program runs, though, it is a Continue
 * pressed twice, and a reload would lose the console and the output.
 */
function runKeys(session: DebugSession) {
  const onKey = (event: KeyboardEvent) => {
    if (event.defaultPrevented || event.altKey || event.metaKey) {
      return;
    }
    const { run } = session;
    const shift = event.shiftKey;
    let ran = false;
    if (event.ctrlKey) {
      ran = event.key === "F5" && shift && run.restart();
    } else if (event.key === "F5") {
      ran = shift
        ? run.stop()
        : session.status() === "loaded"
          ? run.start()
          : run.continue() || run.again() || session.moving();
    } else if (event.key === "F6" && !shift) {
      ran = run.pause();
    } else if (event.key === "F10" && !shift) {
      ran = run.step("next");
    } else if (event.key === "F11") {
      ran = run.step(shift ? "stepOut" : "stepIn");
    }
    if (ran) {
      event.preventDefault();
    }
  };
  onSettled(() => {
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });
}

interface DebuggerProps {
  title: string;
  connection: Connection;
}

function LocalDebugger(props: { title: string; role: "control" | "view" | null }) {
  // Read once: a connection lives as long as the page, and a prop getter would make a new one.
  const connection = useLocalConnection(untrack(() => props.role));
  return <Debugger title={props.title} connection={connection} />;
}

function Debugger(props: DebuggerProps) {
  const connection = untrack(() => props.connection);
  const session = createDebugSession(connection);
  const [query, setQuery] = useQuery(FOCUS);
  const focus = (): Focus => query();
  const setFocus = (next: Focus) => setQuery(next, { replace: true });
  // Each stop or frame pick moves the view to it, except the first: a shared link opened on a
  // stopped program keeps the place it points at. Frames exist only while stopped, so running,
  // and values changing in place, move nothing.
  let keepLink = untrack(() => query().src !== "");
  let followed: string | null = null;
  let ledTo: Focus | null = null;
  createEffect(
    () => {
      const frame = session.frame();
      const stop = session.stops()[0]?.seq ?? 0;
      return frame ? `${stop}:${session.threadId()}:${frame.id}` : null;
    },
    (key) => {
      // A stop's details filling in later runs this again, but it is not a new place to go.
      const frame = untrack(session.frame);
      if (key === null || key === followed || frame === null) {
        return;
      }
      followed = key;
      if (keepLink) {
        keepLink = false;
        return;
      }
      ledTo = { src: frame.source?.path ?? "", line: frame.line };
      setFocus(ledTo);
    },
  );
  // The line it was last stopped at says nothing once the program ends. A line someone picked stays.
  createEffect(
    () => session.phase() === "ended",
    (ended) => {
      const now = untrack(focus);
      if (ended && now.src === ledTo?.src && now.line === ledTo.line) {
        setFocus({ src: now.src, line: 0 });
      }
    },
  );
  // The dock is made below; Mem buttons only run after it exists.
  let dock: Dock | undefined;
  const showMemory = (address: string) => {
    session.setMemoryAt(address);
    dock?.show("memory");
  };
  const context: PaneContext = { session, focus, setFocus, showMemory };
  dock = createDock({ panes: PANES, context: () => context, presets: DEBUG_PRESETS });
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
        control(
          "start",
          "Start",
          "F5",
          () => session.can.start() || session.can.again(),
          () => session.run.start() || session.run.again(),
        ),
        control("continue", "Continue", "F5", session.can.continue, session.run.continue),
        control("pause", "Pause", "F6", session.can.pause, session.run.pause),
        { kind: "separator", id: "before-steps" },
        control("step-over", "Step over", "F10", session.can.step, () => session.run.step("next")),
        control("step-into", "Step into", "F11", session.can.step, () =>
          session.run.step("stepIn"),
        ),
        control("step-out", "Step out", "Shift+F11", session.can.step, () =>
          session.run.step("stepOut"),
        ),
        {
          kind: "item",
          id: "step-by-instruction",
          label: "Step by instruction",
          get checked() {
            return session.granularity() === "instruction";
          },
          get disabled() {
            return !session.canControl() || session.core();
          },
          run: () => session.setGranularity((now) => (now === "line" ? "instruction" : "line")),
        },
        { kind: "separator", id: "after-steps" },
        control("restart", "Restart", "Ctrl+Shift+F5", session.can.restart, session.run.restart),
        control("stop", "Stop", "Shift+F5", session.can.stop, session.run.stop),
      ],
    },
  ];

  return (
    <div class={styles.workspace}>
      <h1 class="visually-hidden">{props.title}</h1>
      <div class={styles.toolbar}>
        <WorkspaceMenus menus={menus} />
        <RunToolbar session={session} />
        <ConnectionBar connection={connection} status={session.shownStatus()} />
      </div>
      <DockView dock={dock} label={`${props.title} panes`} />
    </div>
  );
}

/** /app/debug/s/:session: microscope web's local debug session. */
export function DebugWorkspace(props: { session: string }) {
  const runtime = useRuntime();
  const role = runtime.mode === "local" ? runtime.local.role : null;
  return <LocalDebugger title={`Debug session ${props.session}`} role={role} />;
}
